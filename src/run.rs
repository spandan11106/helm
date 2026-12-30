use crate::config::{Config, Limits};
use crate::handoff::{
    self, Finding, Implemented, MainPlan, MainReport, Review, TeamPlan, TeamTask, TriageReport,
};
use crate::opencode::{AgentRole, Opencode, Usage};
use crate::workspace::Workspace;
use anyhow::{Context, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Approved,
    Frozen { reason: String },
}

impl Outcome {
    pub fn is_approved(&self) -> bool {
        matches!(self, Outcome::Approved)
    }

    pub fn describe(&self) -> String {
        match self {
            Outcome::Approved => "approved".to_string(),
            Outcome::Frozen { reason } => format!("frozen: {reason}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub task: String,
    pub plan_doc: Option<String>,
    pub repo: PathBuf,
    pub run_dir: PathBuf,
    pub worktree: PathBuf,
    pub base_commit: String,
    pub branch: String,
    pub limits: Limits,
    pub main_session: Option<String>,
    pub main_plan: Option<MainPlan>,
    pub main_usage: Option<Usage>,
    pub main_report: Option<MainReport>,
    pub main_report_usage: Option<Usage>,
    pub main_report_error: Option<String>,
    pub freeze_reports: Vec<FreezeReport>,
    pub teams: Vec<TeamRecord>,
    pub totals: Usage,
    pub outcome: Option<Outcome>,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamRecord {
    pub team_id: String,
    pub title: String,
    pub task: String,
    pub depth: u32,
    pub fast_path: bool,
    pub review_skipped: bool,
    pub worktree: PathBuf,
    pub branch: String,
    pub base_commit: String,
    pub planner_session: Option<String>,
    pub plan: Option<TeamPlan>,
    pub planner_usage: Option<Usage>,
    pub triage_summary: Option<String>,
    pub triage_usage: Option<Usage>,
    pub triage_review_usage: Option<Usage>,
    pub children: Vec<TeamRecord>,
    pub implementer_session: Option<String>,
    pub rounds: Vec<RoundRecord>,
    pub outcome: Option<Outcome>,
}

impl TeamRecord {
    fn new(
        team_id: String,
        title: String,
        task: String,
        depth: u32,
        worktree: PathBuf,
        branch: String,
        base_commit: String,
    ) -> Self {
        Self {
            team_id,
            title,
            task,
            depth,
            fast_path: false,
            review_skipped: false,
            worktree,
            branch,
            base_commit,
            planner_session: None,
            plan: None,
            planner_usage: None,
            triage_summary: None,
            triage_usage: None,
            triage_review_usage: None,
            children: Vec::new(),
            implementer_session: None,
            rounds: Vec::new(),
            outcome: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundRecord {
    pub round: u32,
    pub commit: Option<String>,
    pub implemented: Option<Implemented>,
    pub implementer_usage: Option<Usage>,
    pub checks: Option<CheckSummary>,
    pub reviewer_session: Option<String>,
    pub review: Option<Review>,
    pub reviewer_usage: Option<Usage>,
}

impl RoundRecord {
    fn new(round: u32) -> Self {
        Self {
            round,
            commit: None,
            implemented: None,
            implementer_usage: None,
            checks: None,
            reviewer_session: None,
            review: None,
            reviewer_usage: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckSummary {
    pub passed: bool,
    pub output: String,
}

/// A frozen sub-team reported back to the main agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FreezeReport {
    pub team_id: String,
    pub title: String,
    pub task: String,
    pub depth: u32,
    pub reason: String,
    pub branch: String,
    pub worktree: PathBuf,
    pub round: Option<u32>,
    pub implemented_summary: Option<String>,
    pub triage_summary: Option<String>,
    pub findings: Vec<Finding>,
    pub checks: Option<CheckSummary>,
}

struct RunState {
    record: RunRecord,
    run_dir: PathBuf,
    stop: Option<String>,
    active_sessions: HashSet<String>,
    turn_limiter: Arc<Semaphore>,
}

type SharedState = Arc<Mutex<RunState>>;

/// Run one task against the git repository at `repo`, persisting state under `~/.helm`.
pub async fn execute(repo: &Path, task: &str, plan_doc: Option<&str>) -> Result<RunRecord> {
    let repo = repo
        .canonicalize()
        .with_context(|| format!("failed to resolve repo path {}", repo.display()))?;
    let cfg = Config::load(&repo.join("helm.toml"))?;

    let run_id = format!("run-{}-{}", now_ms(), std::process::id());
    let run_dir = helm_runs_dir()?.join(&run_id);
    fs::create_dir_all(&run_dir)
        .with_context(|| format!("failed to create {}", run_dir.display()))?;

    let ws = Workspace::create(&repo, &run_id, &run_dir)?;
    let now = now_ms();
    let record = RunRecord {
        run_id,
        task: task.to_string(),
        plan_doc: plan_doc.map(str::to_string),
        repo,
        run_dir: run_dir.clone(),
        worktree: ws.worktree().to_path_buf(),
        base_commit: ws.base_commit().to_string(),
        branch: ws.branch().to_string(),
        limits: cfg.limits.clone(),
        main_session: None,
        main_plan: None,
        main_usage: None,
        main_report: None,
        main_report_usage: None,
        main_report_error: None,
        freeze_reports: Vec::new(),
        teams: Vec::new(),
        totals: Usage::default(),
        outcome: None,
        started_at_ms: now,
        updated_at_ms: now,
    };

    let turn_limiter = Arc::new(Semaphore::new(cfg.limits.max_parallel_turns.max(1) as usize));
    let state: SharedState = Arc::new(Mutex::new(RunState {
        record,
        run_dir: run_dir.clone(),
        stop: None,
        active_sessions: HashSet::new(),
        turn_limiter,
    }));
    {
        let guard = state.lock().await;
        save_run(&guard.run_dir, &guard.record)?;
    }

    let cfg = Arc::new(cfg);
    let result = run_loop(
        state.clone(),
        cfg,
        ws,
        task.to_string(),
        plan_doc.map(str::to_string),
    )
    .await;

    match result {
        Ok(outcome) => {
            update_state(&state, |s| {
                s.record.outcome = Some(outcome);
                Ok(())
            })
            .await?;
        }
        Err(err) => {
            let reason = format!("error: {err:#}");
            let _ = update_state(&state, |s| {
                s.record.outcome = Some(Outcome::Frozen { reason });
                Ok(())
            })
            .await;
            return Err(err);
        }
    }

    let record = state.lock().await.record.clone();
    Ok(record)
}

async fn run_loop(
    state: SharedState,
    cfg: Arc<Config>,
    root_ws: Workspace,
    task: String,
    plan_doc: Option<String>,
) -> Result<Outcome> {
    let run_dir = snapshot(&state, |r| r.run_dir.clone()).await;
    let log_dir = run_dir.join("logs");
    fs::create_dir_all(&log_dir)
        .with_context(|| format!("failed to create {}", log_dir.display()))?;

    let oc = Arc::new(Opencode::start(root_ws.worktree(), &run_dir, &cfg).await?);
    let main_session = oc
        .new_session(AgentRole::Main, root_ws.worktree())
        .await
        .context("failed to create main agent session")?;
    update_state(&state, |s| {
        s.record.main_session = Some(main_session.clone());
        Ok(())
    })
    .await?;

    if let Some(reason) = stop_reason(&state).await {
        return Ok(Outcome::Frozen {
            reason: format!("run stopped: {reason}"),
        });
    }

    let prompt = handoff::main_prompt(&task, plan_doc.as_deref());
    let (main_plan, usage): (MainPlan, Usage) = oc
        .turn(&main_session, &prompt)
        .await
        .context("main agent turn failed")?;
    update_state(&state, |s| {
        s.record.totals.add(&usage);
        s.record.main_plan = Some(main_plan.clone());
        s.record.main_usage = Some(usage);
        Ok(())
    })
    .await?;

    if main_plan.teams.is_empty() {
        return Ok(Outcome::Frozen {
            reason: "main agent returned no sub-teams".to_string(),
        });
    }

    // Run top-level teams as a dependency-aware DAG in waves: independent teams
    // run in parallel; dependent teams branch from the merged parent afterwards.
    let fast_path = cfg.limits.fast_path && main_plan.teams.len() == 1;
    let first_frozen = run_sibling_teams(
        state.clone(),
        oc.clone(),
        cfg.clone(),
        &root_ws,
        None,
        &main_plan.teams,
        "",
        0,
        fast_path,
    )
    .await?;

    let reports = snapshot(&state, collect_freeze_reports).await;
    if reports.is_empty() && first_frozen.is_none() {
        return Ok(Outcome::Approved);
    }

    update_state(&state, |s| {
        s.record.freeze_reports = reports.clone();
        Ok(())
    })
    .await?;

    // Report frozen sub-teams back to the main agent.
    let report_markdown = render_freeze_reports(&reports);
    let prompt = handoff::main_freeze_prompt(&report_markdown);
    match oc.turn::<MainReport>(&main_session, &prompt).await {
        Ok((report, usage)) => {
            update_state(&state, |s| {
                s.record.totals.add(&usage);
                s.record.main_report = Some(report);
                s.record.main_report_usage = Some(usage);
                Ok(())
            })
            .await?;
        }
        Err(err) => {
            update_state(&state, |s| {
                s.record.main_report_error = Some(format!("{err:#}"));
                Ok(())
            })
            .await?;
        }
    }

    let reason = first_frozen
        .or_else(|| reports.first().map(|r| r.reason.clone()))
        .unwrap_or_else(|| "sub-team frozen".to_string());
    Ok(Outcome::Frozen { reason })
}

/// Boxed entry point for a team task. The explicit `Send` bound lets recursive
/// team spawning through `JoinSet` type-check cleanly.
fn run_team(
    state: SharedState,
    oc: Arc<Opencode>,
    cfg: Arc<Config>,
    path: Vec<usize>,
    depth: u32,
) -> Pin<Box<dyn Future<Output = Result<Outcome>> + Send + 'static>> {
    Box::pin(run_team_inner(state, oc, cfg, path, depth))
}

/// Run one team in its own worktree: planner -> optional parallel sub-teams ->
/// implementer/reviewer loop. A team that cannot finish is marked `Frozen`, its
/// worktree is preserved, and the stop signal is raised for siblings.
async fn run_team_inner(
    state: SharedState,
    oc: Arc<Opencode>,
    cfg: Arc<Config>,
    path: Vec<usize>,
    depth: u32,
) -> Result<Outcome> {
    let (repo, root_task, team_id, team_task, worktree, branch, base_commit, fast_path) =
        snapshot(&state, |r| {
            let team = team_at(r, &path);
            (
                r.repo.clone(),
                r.task.clone(),
                team.team_id.clone(),
                TeamTask {
                    id: team.team_id.clone(),
                    title: team.title.clone(),
                    task: team.task.clone(),
                    depends_on: Vec::new(),
                },
                team.worktree.clone(),
                team.branch.clone(),
                team.base_commit.clone(),
                team.fast_path,
            )
        })
        .await;

    if let Some(reason) = stop_reason(&state).await {
        return finish_team(
            &state,
            &path,
            Outcome::Frozen {
                reason: format!("run stopped: {reason}"),
            },
            &oc,
        )
        .await;
    }

    let team_ws = match Workspace::create_from(&repo, &worktree, &branch, &base_commit) {
        Ok(ws) => ws,
        Err(err) => {
            let reason = format!("failed to create team worktree: {err:#}");
            return finish_team(&state, &path, Outcome::Frozen { reason }, &oc).await;
        }
    };

    // 1. Plan this team's work. Fast-path teams skip the separate planner call
    // and let the implementer do a tiny inline plan in the same turn.
    let plan: TeamPlan = if fast_path {
        let synthetic = TeamPlan {
            summary: format!("Fast path (inline plan): {}", team_task.task),
            steps: Vec::new(),
            placement: Vec::new(),
            decisions: Vec::new(),
            use_subteams: false,
            subtasks: Vec::new(),
        };
        update_state(&state, |s| {
            team_mut(&mut s.record, &path).plan = Some(synthetic.clone());
            Ok(())
        })
        .await?;
        synthetic
    } else {
        let planner_session = oc
            .new_session(AgentRole::Planner, team_ws.worktree())
            .await
            .with_context(|| format!("failed to create planner session for team {team_id}"))?;
        update_state(&state, |s| {
            team_mut(&mut s.record, &path).planner_session = Some(planner_session.clone());
            Ok(())
        })
        .await?;

        let prompt = handoff::planner_prompt(&root_task, &team_task, depth, cfg.limits.max_depth);
        let (plan, usage): (TeamPlan, Usage) = match team_turn::<TeamPlan>(
            &state,
            &oc,
            &path,
            &planner_session,
            &prompt,
            &format!("planner turn for team {team_id}"),
        )
        .await?
        {
            Ok(value) => value,
            Err(outcome) => return Ok(outcome),
        };
        update_state(&state, |s| {
            s.record.totals.add(&usage);
            let team = team_mut(&mut s.record, &path);
            team.plan = Some(plan.clone());
            team.planner_usage = Some(usage);
            Ok(())
        })
        .await?;
        plan
    };

    // 2. Optionally run nested sub-sub-teams in parallel, then merge them into
    // this team's worktree.
    let mut child_summaries = Vec::new();
    let should_delegate =
        plan.use_subteams && !plan.subtasks.is_empty() && depth < cfg.limits.max_depth;
    if should_delegate {
        if let Some(reason) = run_sibling_teams(
            state.clone(),
            oc.clone(),
            cfg.clone(),
            &team_ws,
            Some(&path),
            &plan.subtasks,
            &format!("{team_id}."),
            depth + 1,
            false,
        )
        .await?
        {
            return finish_team(&state, &path, Outcome::Frozen { reason }, &oc).await;
        }

        child_summaries = snapshot(&state, |r| {
            (0..plan.subtasks.len())
                .map(|index| team_summary(r, &sibling_path(Some(&path), index)))
                .collect()
        })
        .await;
    }

    // 3. Implement and review loop for this team.
    if let Some(reason) = stop_reason(&state).await {
        return finish_team(
            &state,
            &path,
            Outcome::Frozen {
                reason: format!("run stopped: {reason}"),
            },
            &oc,
        )
        .await;
    }
    let implementer_session = oc
        .new_session(AgentRole::Implementer, team_ws.worktree())
        .await
        .with_context(|| format!("failed to create implementer session for team {team_id}"))?;
    update_state(&state, |s| {
        team_mut(&mut s.record, &path).implementer_session = Some(implementer_session.clone());
        Ok(())
    })
    .await?;

    let run_dir = snapshot(&state, |r| r.run_dir.clone()).await;
    let checks_log_dir = run_dir.join("logs").join(format!("team-{team_id}"));
    let mut feedback = String::new();
    let mut past: Vec<Finding> = Vec::new();
    let mut previous_feedback: Option<String> = None;
    let mut previous_commit = Some(
        team_ws
            .head()
            .with_context(|| format!("failed to resolve HEAD for team {team_id}"))?,
    );
    let mut last_reviewed_commit: Option<String> = None;
    let mut implementer_escalated = false;
    let mut failed_rounds: u32 = 0;
    let mut force_review = false;

    for round in 1..=cfg.limits.max_rounds {
        if let Some(reason) = stop_reason(&state).await {
            return finish_team(
                &state,
                &path,
                Outcome::Frozen {
                    reason: format!("run stopped: {reason}"),
                },
                &oc,
            )
            .await;
        }

        // Escalate to a stronger implementer model after the configured round.
        if !implementer_escalated && failed_rounds >= cfg.limits.escalate_after_failed_rounds {
            if let Some(model) = cfg.roles.implementer.escalation_model.as_deref() {
                oc.switch_model(&implementer_session, model)
                    .await
                    .with_context(|| {
                        format!("failed to switch implementer model for team {team_id}")
                    })?;
                implementer_escalated = true;
            }
        }

        update_state(&state, |s| {
            team_mut(&mut s.record, &path)
                .rounds
                .push(RoundRecord::new(round));
            Ok(())
        })
        .await?;

        let prompt =
            handoff::implement_prompt(&team_task, &plan, &child_summaries, &feedback, &past);
        let (implemented, usage): (Implemented, Usage) = match team_turn::<Implemented>(
            &state,
            &oc,
            &path,
            &implementer_session,
            &prompt,
            &format!("implementer turn for team {team_id} round {round}"),
        )
        .await?
        {
            Ok(value) => value,
            Err(outcome) => return Ok(outcome),
        };
        update_state(&state, |s| {
            s.record.totals.add(&usage);
            let team = team_mut(&mut s.record, &path);
            let rr = team.rounds.last_mut().expect("round just pushed");
            rr.implemented = Some(implemented.clone());
            rr.implementer_usage = Some(usage);
            Ok(())
        })
        .await?;

        let commit = team_ws
            .commit(round)
            .with_context(|| format!("failed to commit team {team_id} round {round}"))?;
        let made_changes = previous_commit.as_deref() != Some(commit.as_str());
        previous_commit = Some(commit.clone());
        update_state(&state, |s| {
            team_mut(&mut s.record, &path)
                .rounds
                .last_mut()
                .expect("round exists")
                .commit = Some(commit.clone());
            Ok(())
        })
        .await?;

        let checks = team_ws
            .run_checks(&cfg.checks.commands, round, &checks_log_dir)
            .await
            .with_context(|| format!("failed to run checks for team {team_id} round {round}"))?;
        update_state(&state, |s| {
            team_mut(&mut s.record, &path)
                .rounds
                .last_mut()
                .expect("round exists")
                .checks = Some(CheckSummary {
                passed: checks.passed,
                output: checks.output.clone(),
            });
            Ok(())
        })
        .await?;

        if !checks.passed {
            if !made_changes {
                let reason = format!(
                    "no progress: implementer made no changes in round {round} for sub-team {team_id} and checks still fail"
                );
                if let Some(outcome) = try_triage(
                    &state,
                    &oc,
                    &cfg,
                    &path,
                    &team_ws,
                    &team_task,
                    &plan,
                    &reason,
                    &past,
                    Some(&checks.output),
                    round,
                    &checks_log_dir,
                    &past,
                )
                .await?
                {
                    return Ok(outcome);
                }
                return finish_team(
                    &state,
                    &path,
                    Outcome::Frozen {
                        reason: format!("{reason} (triage attempt failed)"),
                    },
                    &oc,
                )
                .await;
            }
            force_review = true;
            failed_rounds += 1;
            feedback = excerpt(&checks.output, 4000);
            continue;
        }

        // Fast path: a small passing diff is approved after checks without a
        // separate reviewer call. Reviewer runs if checks ever failed (above)
        // or the diff exceeds the configured size thresholds.
        if fast_path && !force_review {
            let stats = team_ws
                .diff_stats()
                .with_context(|| format!("failed to compute diff stats for team {team_id}"))?;
            if stats.files <= cfg.limits.fast_path_max_files as usize
                && stats.changed_lines <= cfg.limits.fast_path_max_changed_lines as usize
            {
                update_state(&state, |s| {
                    team_mut(&mut s.record, &path).review_skipped = true;
                    Ok(())
                })
                .await?;
                return finish_team(&state, &path, Outcome::Approved, &oc).await;
            }
        }

        if let Some(reason) = stop_reason(&state).await {
            return finish_team(
                &state,
                &path,
                Outcome::Frozen {
                    reason: format!("run stopped: {reason}"),
                },
                &oc,
            )
            .await;
        }

        let reviewer_escalation = if failed_rounds >= cfg.limits.escalate_after_failed_rounds {
            cfg.roles.reviewer.escalation_model.as_deref()
        } else {
            None
        };
        let reviewer_session = oc
            .new_session_with_model(AgentRole::Reviewer, team_ws.worktree(), reviewer_escalation)
            .await
            .with_context(|| {
                format!("failed to create reviewer session for team {team_id} round {round}")
            })?;
        update_state(&state, |s| {
            team_mut(&mut s.record, &path)
                .rounds
                .last_mut()
                .expect("round exists")
                .reviewer_session = Some(reviewer_session.clone());
            Ok(())
        })
        .await?;

        // First review gets the whole team diff; later reviews get only changes
        // since the previous review (plus the accumulated findings).
        let diff = match &last_reviewed_commit {
            Some(previous) => team_ws.diff_range(previous, &commit).with_context(|| {
                format!("failed to compute incremental diff for team {team_id} round {round}")
            })?,
            None => team_ws.diff_from_base().with_context(|| {
                format!("failed to compute diff for team {team_id} round {round}")
            })?,
        };
        let prompt = handoff::review_prompt(&team_task, &plan, &diff, &implemented, &past);
        let (review, usage): (Review, Usage) = match team_turn::<Review>(
            &state,
            &oc,
            &path,
            &reviewer_session,
            &prompt,
            &format!("reviewer turn for team {team_id} round {round}"),
        )
        .await?
        {
            Ok(value) => value,
            Err(outcome) => return Ok(outcome),
        };
        update_state(&state, |s| {
            s.record.totals.add(&usage);
            let rr = team_mut(&mut s.record, &path)
                .rounds
                .last_mut()
                .expect("round exists");
            rr.review = Some(review.clone());
            rr.reviewer_usage = Some(usage);
            Ok(())
        })
        .await?;

        last_reviewed_commit = Some(commit);

        if review.is_approved() {
            return finish_team(&state, &path, Outcome::Approved, &oc).await;
        }

        if !made_changes {
            let reason = format!(
                "no progress: implementer made no changes in round {round} for sub-team {team_id} but reviewer still has blocking findings"
            );
            if let Some(outcome) = try_triage(
                &state,
                &oc,
                &cfg,
                &path,
                &team_ws,
                &team_task,
                &plan,
                &reason,
                &review.findings,
                None,
                round,
                &checks_log_dir,
                &past,
            )
            .await?
            {
                return Ok(outcome);
            }
            return finish_team(
                &state,
                &path,
                Outcome::Frozen {
                    reason: format!("{reason} (triage attempt failed)"),
                },
                &oc,
            )
            .await;
        }

        let new_feedback = handoff::render_findings(&review.findings);
        if previous_feedback.as_deref() == Some(new_feedback.as_str()) {
            let reason = format!(
                "no progress: reviewer reported identical findings twice for sub-team {team_id} (round {round})"
            );
            if let Some(outcome) = try_triage(
                &state,
                &oc,
                &cfg,
                &path,
                &team_ws,
                &team_task,
                &plan,
                &reason,
                &review.findings,
                None,
                round,
                &checks_log_dir,
                &past,
            )
            .await?
            {
                return Ok(outcome);
            }
            return finish_team(
                &state,
                &path,
                Outcome::Frozen {
                    reason: format!("{reason} (triage attempt failed)"),
                },
                &oc,
            )
            .await;
        }
        failed_rounds += 1;
        previous_feedback = Some(new_feedback.clone());
        feedback = new_feedback;
        extend_past(&mut past, review.findings);
    }

    let reason = format!(
        "max_rounds ({}) reached without approval for sub-team {team_id}",
        cfg.limits.max_rounds
    );
    if let Some(outcome) = try_triage(
        &state,
        &oc,
        &cfg,
        &path,
        &team_ws,
        &team_task,
        &plan,
        &reason,
        &past,
        None,
        cfg.limits.max_rounds,
        &checks_log_dir,
        &past,
    )
    .await?
    {
        return Ok(outcome);
    }
    finish_team(
        &state,
        &path,
        Outcome::Frozen {
            reason: format!("{reason} (triage attempt failed)"),
        },
        &oc,
    )
    .await
}

/// One cheap triage attempt before a frozen team is escalated to the main agent.
/// The triage agent may edit the team's worktree; changes are committed and
/// verified with checks + a fresh reviewer. Returns `Some(outcome)` when the
/// outcome is final (rescued or a triage-turn failure already froze the team),
/// `None` when triage failed and the caller should freeze and report to main.
#[allow(clippy::too_many_arguments)]
async fn try_triage(
    state: &SharedState,
    oc: &Opencode,
    cfg: &Config,
    path: &[usize],
    team_ws: &Workspace,
    team_task: &TeamTask,
    plan: &TeamPlan,
    reason: &str,
    findings: &[Finding],
    checks_output: Option<&str>,
    round: u32,
    checks_log_dir: &Path,
    past: &[Finding],
) -> Result<Option<Outcome>> {
    if stop_reason(state).await.is_some() {
        return Ok(None);
    }
    let team_id = snapshot(state, |r| team_at(r, path).team_id.clone()).await;

    let triage_session = oc
        .new_session(AgentRole::Triage, team_ws.worktree())
        .await
        .with_context(|| format!("failed to create triage session for team {team_id}"))?;
    let prompt = handoff::triage_prompt(team_task, plan, reason, findings, checks_output);
    let (report, usage): (TriageReport, Usage) = match team_turn::<TriageReport>(
        state,
        oc,
        path,
        &triage_session,
        &prompt,
        &format!("triage turn for team {team_id}"),
    )
    .await?
    {
        Ok(value) => value,
        Err(outcome) => return Ok(Some(outcome)),
    };
    update_state(state, |s| {
        s.record.totals.add(&usage);
        let team = team_mut(&mut s.record, path);
        team.triage_usage = Some(usage);
        team.triage_summary = Some(report.summary.clone());
        Ok(())
    })
    .await?;

    if !report.changed {
        return Ok(None);
    }
    let before_head = team_ws
        .head()
        .with_context(|| format!("failed to resolve HEAD before triage for team {team_id}"))?;
    let triage_round = round + 1;
    let commit = team_ws
        .commit(triage_round)
        .with_context(|| format!("failed to commit triage changes for team {team_id}"))?;
    if commit == before_head {
        return Ok(None);
    }

    let checks = team_ws
        .run_checks(&cfg.checks.commands, triage_round, checks_log_dir)
        .await
        .with_context(|| format!("failed to run checks after triage for team {team_id}"))?;
    if !checks.passed {
        return Ok(None);
    }

    // Fresh reviewer verifies the triage fix; use the reviewer escalation model
    // when configured because this is already a recovery attempt.
    let reviewer_session = oc
        .new_session_with_model(
            AgentRole::Reviewer,
            team_ws.worktree(),
            cfg.roles.reviewer.escalation_model.as_deref(),
        )
        .await
        .with_context(|| format!("failed to create triage reviewer session for team {team_id}"))?;
    let diff = team_ws
        .diff_from_base()
        .with_context(|| format!("failed to compute diff after triage for team {team_id}"))?;
    let done = Implemented {
        summary: report.summary.clone(),
        decisions: report.decisions.clone(),
        unsure: Vec::new(),
    };
    let prompt = handoff::review_prompt(team_task, plan, &diff, &done, past);
    let (review, review_usage): (Review, Usage) = match team_turn::<Review>(
        state,
        oc,
        path,
        &reviewer_session,
        &prompt,
        &format!("triage verification review for team {team_id}"),
    )
    .await?
    {
        Ok(value) => value,
        Err(outcome) => return Ok(Some(outcome)),
    };
    update_state(state, |s| {
        s.record.totals.add(&review_usage);
        team_mut(&mut s.record, path).triage_review_usage = Some(review_usage);
        Ok(())
    })
    .await?;

    if review.is_approved() {
        return Ok(Some(finish_team(state, path, Outcome::Approved, oc).await?));
    }
    Ok(None)
}

fn sibling_path(parent: Option<&[usize]>, index: usize) -> Vec<usize> {
    let mut path = parent.map(|p| p.to_vec()).unwrap_or_default();
    path.push(index);
    path
}

/// Run a group of sibling teams in dependency waves. Independent teams run in
/// parallel; after each wave, approved teams are merged into `parent_ws`, and
/// the next wave branches from the updated parent HEAD so integration teams see
/// the modules produced upstream.
#[allow(clippy::too_many_arguments)]
async fn run_sibling_teams(
    state: SharedState,
    oc: Arc<Opencode>,
    cfg: Arc<Config>,
    parent_ws: &Workspace,
    parent_path: Option<&[usize]>,
    plan_tasks: &[TeamTask],
    id_prefix: &str,
    depth: u32,
    fast_path: bool,
) -> Result<Option<String>> {
    let count = plan_tasks.len();
    if count == 0 {
        return Ok(None);
    }

    let (run_dir, run_id, existing_teams) = snapshot(&state, |r| {
        (r.run_dir.clone(), r.run_id.clone(), count_teams(r))
    })
    .await;
    if existing_teams + count > cfg.limits.max_teams as usize {
        return Ok(Some(format!(
            "requested {count} sub-teams, exceeding max_teams ({})",
            cfg.limits.max_teams
        )));
    }

    // Validate sibling ids and dependencies before creating any worktrees.
    let mut id_to_index: HashMap<String, usize> = HashMap::new();
    for (index, task) in plan_tasks.iter().enumerate() {
        let id = task.id.trim();
        if id.is_empty() {
            return Ok(Some(format!("plan task {index} is missing an id")));
        }
        if id_to_index.insert(id.to_string(), index).is_some() {
            return Ok(Some(format!("plan has duplicate team id {id:?}")));
        }
    }
    let mut deps: Vec<Vec<usize>> = Vec::with_capacity(count);
    for task in plan_tasks {
        let own_index = id_to_index[task.id.trim()];
        let mut task_deps = Vec::new();
        for dep in &task.depends_on {
            let Some(&dep_index) = id_to_index.get(dep.trim()) else {
                return Ok(Some(format!(
                    "team {:?} depends on unknown team id {:?}",
                    task.id, dep
                )));
            };
            if dep_index == own_index {
                return Ok(Some(format!("team {:?} depends on itself", task.id)));
            }
            if !task_deps.contains(&dep_index) {
                task_deps.push(dep_index);
            }
        }
        deps.push(task_deps);
    }

    // Pre-create records in plan order so paths/indices stay stable; the base
    // commit is filled in when the team's dependency wave becomes ready.
    update_state(&state, |s| {
        for (index, task) in plan_tasks.iter().enumerate() {
            let team_id = format!("{id_prefix}{}", index + 1);
            let worktree = run_dir.join("teams").join(&team_id).join("worktree");
            let branch = format!("helm-team/{run_id}/{team_id}");
            let mut record = TeamRecord::new(
                team_id,
                task.title.clone(),
                task.task.clone(),
                depth,
                worktree,
                branch,
                String::new(),
            );
            record.fast_path = fast_path;
            match parent_path {
                Some(parent) => team_mut(&mut s.record, parent).children.push(record),
                None => s.record.teams.push(record),
            }
        }
        Ok(())
    })
    .await?;

    let mut done = vec![false; count];
    let mut completed = 0usize;
    while completed < count {
        if let Some(reason) = stop_reason(&state).await {
            return Ok(Some(reason));
        }
        let ready: Vec<usize> = (0..count)
            .filter(|&i| !done[i] && deps[i].iter().all(|&dep| done[dep]))
            .collect();
        if ready.is_empty() {
            return Ok(Some(
                "plan dependency cycle detected among sibling sub-teams".to_string(),
            ));
        }

        let base = parent_ws
            .head()
            .context("failed to resolve parent workspace HEAD")?;
        update_state(&state, |s| {
            for &i in &ready {
                let path = sibling_path(parent_path, i);
                team_mut(&mut s.record, &path).base_commit = base.clone();
            }
            Ok(())
        })
        .await?;

        let mut set = JoinSet::new();
        for &i in &ready {
            set.spawn(run_team(
                state.clone(),
                oc.clone(),
                cfg.clone(),
                sibling_path(parent_path, i),
                depth,
            ));
        }
        join_team_set(&state, &mut set).await?;

        let mut wave_freeze: Option<String> = None;
        for &i in &ready {
            let path = sibling_path(parent_path, i);
            let (team_id, team_branch, outcome) = snapshot(&state, |r| {
                let team = team_at(r, &path);
                (
                    team.team_id.clone(),
                    team.branch.clone(),
                    team.outcome.clone(),
                )
            })
            .await;

            match outcome {
                Some(Outcome::Approved) => {
                    let message = format!("helm: merge sub-team {team_id}");
                    if let Err(err) = parent_ws.merge_branch(&team_branch, &message) {
                        let reason = format!("merge into parent workspace failed: {err:#}");
                        finish_team(
                            &state,
                            &path,
                            Outcome::Frozen {
                                reason: reason.clone(),
                            },
                            &oc,
                        )
                        .await?;
                        wave_freeze =
                            Some(format!("sub-team {team_id} could not be merged: {reason}"));
                        break;
                    }
                }
                Some(Outcome::Frozen { reason }) => {
                    wave_freeze = Some(format!("sub-team {team_id} frozen: {reason}"));
                    break;
                }
                None => {
                    let reason = format!("sub-team {team_id} ended without an outcome");
                    finish_team(
                        &state,
                        &path,
                        Outcome::Frozen {
                            reason: reason.clone(),
                        },
                        &oc,
                    )
                    .await?;
                    wave_freeze = Some(reason);
                    break;
                }
            }

            done[i] = true;
            completed += 1;
        }

        if let Some(reason) = wave_freeze {
            update_state(&state, |s| {
                for (i, was_done) in done.iter().enumerate() {
                    if *was_done {
                        continue;
                    }
                    let path = sibling_path(parent_path, i);
                    let team = team_mut(&mut s.record, &path);
                    if team.outcome.is_none() {
                        team.outcome = Some(Outcome::Frozen {
                            reason: format!("not started after sibling failure: {reason}"),
                        });
                    }
                }
                Ok(())
            })
            .await?;
            request_stop(&state, reason.clone()).await;
            return Ok(Some(reason));
        }
    }

    Ok(None)
}

async fn join_team_set(state: &SharedState, set: &mut JoinSet<Result<Outcome>>) -> Result<()> {
    let mut first_error: Option<anyhow::Error> = None;
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                request_stop(state, format!("sub-team error: {err:#}")).await;
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
            Err(join_err) => {
                let err = anyhow!("sub-team task failed: {join_err}");
                request_stop(state, format!("{err:#}")).await;
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    Ok(())
}

fn team_summary(record: &RunRecord, path: &[usize]) -> String {
    let team = team_at(record, path);
    let mut parts = vec![format!("{} ({}):", team.team_id, team.title)];
    if let Some(plan) = &team.plan {
        parts.push(plan.summary.clone());
    }
    if let Some(round) = team.rounds.last() {
        if let Some(done) = &round.implemented {
            parts.push(done.summary.clone());
        }
        if let Some(commit) = &round.commit {
            let short: String = commit.chars().take(7).collect();
            parts.push(format!("commit {short}"));
        }
    }
    parts.join(" ")
}

fn collect_freeze_reports(record: &RunRecord) -> Vec<FreezeReport> {
    let mut out = Vec::new();
    for team in &record.teams {
        collect_team_freeze(team, &mut out);
    }
    out
}

fn collect_team_freeze(team: &TeamRecord, out: &mut Vec<FreezeReport>) {
    for child in &team.children {
        collect_team_freeze(child, out);
    }
    if let Some(Outcome::Frozen { reason }) = &team.outcome {
        let last_round = team.rounds.last();
        out.push(FreezeReport {
            team_id: team.team_id.clone(),
            title: team.title.clone(),
            task: team.task.clone(),
            depth: team.depth,
            reason: reason.clone(),
            branch: team.branch.clone(),
            worktree: team.worktree.clone(),
            round: last_round.map(|r| r.round),
            implemented_summary: last_round
                .and_then(|r| r.implemented.as_ref().map(|d| d.summary.clone())),
            triage_summary: team.triage_summary.clone(),
            findings: last_round
                .and_then(|r| r.review.as_ref().map(|rev| rev.findings.clone()))
                .unwrap_or_default(),
            checks: last_round.and_then(|r| r.checks.clone()),
        });
    }
}

fn render_freeze_reports(reports: &[FreezeReport]) -> String {
    if reports.is_empty() {
        return "No frozen sub-teams were recorded.".to_string();
    }
    let mut out = String::new();
    for report in reports {
        out.push_str(&format!(
            "## Sub-team {}: {} (depth {})\n\n",
            report.team_id, report.title, report.depth
        ));
        out.push_str(&format!("- Reason: {}\n", report.reason));
        out.push_str(&format!("- Branch: `{}`\n", report.branch));
        out.push_str(&format!(
            "- Worktree preserved at: `{}`\n",
            report.worktree.display()
        ));
        if let Some(round) = report.round {
            out.push_str(&format!("- Last completed round: {round}\n"));
        }
        if let Some(summary) = &report.implemented_summary {
            out.push_str(&format!("- Last implementer summary: {summary}\n"));
        }
        if let Some(summary) = &report.triage_summary {
            out.push_str(&format!("- Cheap triage attempt summary: {summary}\n"));
        }
        out.push_str("\n### Assigned task\n\n");
        out.push_str(&report.task);
        out.push_str("\n\n### Reviewer findings\n\n");
        out.push_str(&handoff::render_findings(&report.findings));
        out.push_str("\n\n");
        if let Some(checks) = &report.checks {
            out.push_str(&format!(
                "### Last checks ({})\n\n```\n{}\n```\n\n",
                if checks.passed { "passed" } else { "failed" },
                excerpt(&checks.output, 4000)
            ));
        }
    }
    out.trim_end().to_string()
}

fn excerpt(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push_str("…[truncated]");
    }
    out
}

async fn finish_team(
    state: &SharedState,
    path: &[usize],
    outcome: Outcome,
    oc: &Opencode,
) -> Result<Outcome> {
    let frozen = match &outcome {
        Outcome::Frozen { reason } => Some(reason.clone()),
        Outcome::Approved => None,
    };
    update_state(state, |s| {
        team_mut(&mut s.record, path).outcome = Some(outcome.clone());
        Ok(())
    })
    .await?;
    if let Some(reason) = frozen {
        request_stop(state, reason).await;
        // Interrupt siblings' in-flight turns so a freeze stops spending promptly.
        let active: Vec<String> = {
            let guard = state.lock().await;
            guard.active_sessions.iter().cloned().collect()
        };
        for session in active {
            let _ = oc.interrupt(&session).await;
        }
    }
    Ok(outcome)
}

async fn request_stop(state: &SharedState, reason: String) {
    let mut guard = state.lock().await;
    if guard.stop.is_none() {
        guard.stop = Some(reason);
    }
}

async fn stop_reason(state: &SharedState) -> Option<String> {
    state.lock().await.stop.clone()
}

async fn tracked_turn<T: DeserializeOwned>(
    state: &SharedState,
    oc: &Opencode,
    session: &str,
    prompt: &str,
) -> Result<(T, Usage)> {
    let limiter = { state.lock().await.turn_limiter.clone() };
    let _permit = limiter
        .acquire_owned()
        .await
        .map_err(|err| anyhow!("turn limiter closed: {err}"))?;
    if let Some(reason) = stop_reason(state).await {
        bail!("run stopped before turn: {reason}");
    }
    {
        let mut guard = state.lock().await;
        guard.active_sessions.insert(session.to_string());
    }
    let result = oc.turn::<T>(session, prompt).await;
    {
        let mut guard = state.lock().await;
        guard.active_sessions.remove(session);
    }
    result
}

/// Run a sub-team turn. If a sibling froze and this in-flight turn was
/// interrupted, freeze this team cleanly instead of failing the whole run.
async fn team_turn<T: DeserializeOwned>(
    state: &SharedState,
    oc: &Opencode,
    path: &[usize],
    session: &str,
    prompt: &str,
    what: &str,
) -> Result<std::result::Result<(T, Usage), Outcome>> {
    match tracked_turn::<T>(state, oc, session, prompt).await {
        Ok(value) => Ok(Ok(value)),
        Err(err) => {
            let reason = match stop_reason(state).await {
                Some(reason) => format!("stopped: {reason}"),
                None => format!("{what} failed: {err:#}"),
            };
            let outcome = Outcome::Frozen { reason };
            let finished = finish_team(state, path, outcome, oc).await?;
            Ok(Err(finished))
        }
    }
}

fn count_teams(record: &RunRecord) -> usize {
    fn count(team: &TeamRecord) -> usize {
        1 + team.children.iter().map(count).sum::<usize>()
    }
    record.teams.iter().map(count).sum()
}

fn extend_past(past: &mut Vec<Finding>, findings: Vec<Finding>) {
    const MAX_PAST_FINDINGS: usize = 20;
    past.extend(findings);
    if past.len() > MAX_PAST_FINDINGS {
        let drain = past.len() - MAX_PAST_FINDINGS;
        past.drain(0..drain);
    }
}

async fn update_state<F>(state: &SharedState, f: F) -> Result<()>
where
    F: FnOnce(&mut RunState) -> Result<()>,
{
    let mut guard = state.lock().await;
    f(&mut guard)?;
    guard.record.updated_at_ms = now_ms();
    save_run(&guard.run_dir, &guard.record)
}

async fn snapshot<T, F>(state: &SharedState, f: F) -> T
where
    F: FnOnce(&RunRecord) -> T,
{
    let guard = state.lock().await;
    f(&guard.record)
}

fn team_at<'a>(record: &'a RunRecord, path: &[usize]) -> &'a TeamRecord {
    let (first, rest) = path.split_first().expect("team path must not be empty");
    let mut team = &record.teams[*first];
    for &index in rest {
        team = &team.children[index];
    }
    team
}

fn team_mut<'a>(record: &'a mut RunRecord, path: &[usize]) -> &'a mut TeamRecord {
    let (first, rest) = path.split_first().expect("team path must not be empty");
    let mut team = &mut record.teams[*first];
    for &index in rest {
        team = &mut team.children[index];
    }
    team
}

fn helm_runs_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .context("HOME is not set; cannot locate ~/.helm")?;
    Ok(home.join(".helm").join("runs"))
}

fn save_run(run_dir: &Path, record: &RunRecord) -> Result<()> {
    let path = run_dir.join("run.json");
    let tmp = run_dir.join("run.json.tmp");
    let mut text = serde_json::to_string_pretty(record).context("failed to serialize run.json")?;
    text.push('\n');
    fs::write(&tmp, text).with_context(|| format!("failed to write {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_limits() -> Limits {
        Limits {
            max_rounds: 1,
            max_depth: 2,
            max_teams: 12,
            max_parallel_turns: 4,
            turn_timeout_secs: 900,
            escalate_after_failed_rounds: 1,
            fast_path: true,
            fast_path_max_files: 5,
            fast_path_max_changed_lines: 250,
        }
    }

    fn sample_run(run_dir: &Path, teams: Vec<TeamRecord>) -> RunRecord {
        RunRecord {
            run_id: "run-test".into(),
            task: "do it".into(),
            plan_doc: None,
            repo: PathBuf::from("/tmp/repo"),
            run_dir: run_dir.to_path_buf(),
            worktree: run_dir.join("worktree"),
            base_commit: "abc".into(),
            branch: "helm/run-test".into(),
            limits: sample_limits(),
            main_session: Some("ses_main".into()),
            main_plan: None,
            main_usage: None,
            main_report: None,
            main_report_usage: None,
            main_report_error: None,
            freeze_reports: Vec::new(),
            teams,
            totals: Usage::default(),
            outcome: None,
            started_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn sample_team(id: &str, depth: u32) -> TeamRecord {
        TeamRecord::new(
            id.into(),
            "title".into(),
            "task".into(),
            depth,
            PathBuf::from(format!("/tmp/teams/{id}/worktree")),
            format!("helm-team/run-test/{id}"),
            "abc".into(),
        )
    }

    #[test]
    fn outcome_serializes_with_status_tag() {
        let approved = serde_json::to_value(Outcome::Approved).unwrap();
        assert_eq!(approved["status"], "approved");

        let frozen = serde_json::to_value(Outcome::Frozen {
            reason: "max rounds".into(),
        })
        .unwrap();
        assert_eq!(frozen["status"], "frozen");
        assert_eq!(frozen["reason"], "max rounds");
    }

    #[test]
    fn usage_accumulates() {
        let mut total = Usage::default();
        total.add(&Usage {
            input_tokens: 3,
            output_tokens: 2,
            reasoning_tokens: 1,
            cache_read_tokens: 4,
            cache_write_tokens: 5,
            cost_usd: 0.5,
        });
        total.add(&Usage {
            input_tokens: 1,
            output_tokens: 1,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cost_usd: 0.25,
        });
        assert_eq!(total.input_tokens, 4);
        assert_eq!(total.output_tokens, 3);
        assert_eq!(total.cache_write_tokens, 5);
        assert!((total.cost_usd - 0.75).abs() < f64::EPSILON);
    }

    #[test]
    fn save_run_writes_valid_json_to_run_dir() {
        let dir = tempfile::tempdir().unwrap();
        let record = sample_run(dir.path(), Vec::new());
        save_run(dir.path(), &record).unwrap();
        let parsed: RunRecord =
            serde_json::from_str(&fs::read_to_string(dir.path().join("run.json")).unwrap())
                .unwrap();
        assert_eq!(parsed.run_id, "run-test");
        assert!(parsed.outcome.is_none());
        assert!(parsed.teams.is_empty());
    }

    #[test]
    fn team_paths_resolve_for_nested_teams() {
        let mut record = sample_run(Path::new("/tmp/r"), vec![sample_team("1", 0)]);
        record.teams[0].children.push(sample_team("1.1", 1));
        record.teams[0].children[0]
            .children
            .push(sample_team("1.1.1", 2));
        assert_eq!(team_at(&record, &[0, 0, 0]).team_id, "1.1.1");
        team_mut(&mut record, &[0, 0]).title = "renamed".into();
        assert_eq!(team_at(&record, &[0, 0]).title, "renamed");
    }

    #[test]
    fn freeze_reports_walk_nested_teams() {
        let mut root = sample_team("1", 0);
        root.outcome = Some(Outcome::Approved);
        let mut child = sample_team("1.1", 1);
        child.outcome = Some(Outcome::Frozen {
            reason: "max_rounds reached".into(),
        });
        root.children.push(child);
        let record = sample_run(Path::new("/tmp/r"), vec![root]);
        let reports = collect_freeze_reports(&record);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].team_id, "1.1");
        let md = render_freeze_reports(&reports);
        assert!(md.contains("max_rounds reached"));
        assert!(md.contains("helm-team/run-test/1.1"));
    }

    #[test]
    fn counts_all_nested_teams() {
        let mut root = sample_team("1", 0);
        root.children.push(sample_team("1.1", 1));
        root.children[0].children.push(sample_team("1.1.1", 2));
        let record = sample_run(Path::new("/tmp/r"), vec![root, sample_team("2", 0)]);
        assert_eq!(count_teams(&record), 4);
    }

    #[test]
    fn findings_history_is_capped() {
        let mut past = Vec::new();
        for i in 0..25 {
            extend_past(
                &mut past,
                vec![Finding {
                    file: format!("f{i}.rs"),
                    problem: "p".into(),
                    blocking: true,
                }],
            );
        }
        assert_eq!(past.len(), 20);
        assert_eq!(past[0].file, "f5.rs");
        assert_eq!(past[19].file, "f24.rs");
    }
}
