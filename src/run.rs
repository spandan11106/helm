use crate::config::{Config, Limits};
use crate::handoff::{self, Finding, Implemented, MainPlan, Review, TeamPlan, TeamTask};
use crate::opencode::{AgentRole, Opencode, Usage};
use crate::workspace::Workspace;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Approved,
    Escalated { reason: String },
}

impl Outcome {
    pub fn is_approved(&self) -> bool {
        matches!(self, Outcome::Approved)
    }

    pub fn describe(&self) -> String {
        match self {
            Outcome::Approved => "approved".to_string(),
            Outcome::Escalated { reason } => format!("escalated: {reason}"),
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
    pub planner_session: Option<String>,
    pub plan: Option<TeamPlan>,
    pub planner_usage: Option<Usage>,
    pub children: Vec<TeamRecord>,
    pub implementer_session: Option<String>,
    pub rounds: Vec<RoundRecord>,
    pub outcome: Option<Outcome>,
}

impl TeamRecord {
    fn new(team_id: String, title: String, task: String, depth: u32) -> Self {
        Self {
            team_id,
            title,
            task,
            depth,
            planner_session: None,
            plan: None,
            planner_usage: None,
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
    let mut record = RunRecord {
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
        teams: Vec::new(),
        totals: Usage::default(),
        outcome: None,
        started_at_ms: now,
        updated_at_ms: now,
    };
    save_run(&run_dir, &record)?;

    match run_loop(&mut record, &cfg, &ws, &run_dir, task, plan_doc).await {
        Ok(outcome) => {
            record.outcome = Some(outcome);
            record.updated_at_ms = now_ms();
            save_run(&run_dir, &record)?;
            Ok(record)
        }
        Err(err) => {
            record.outcome = Some(Outcome::Escalated {
                reason: format!("error: {err:#}"),
            });
            record.updated_at_ms = now_ms();
            let _ = save_run(&run_dir, &record);
            Err(err)
        }
    }
}

async fn run_loop(
    record: &mut RunRecord,
    cfg: &Config,
    ws: &Workspace,
    run_dir: &Path,
    task: &str,
    plan_doc: Option<&str>,
) -> Result<Outcome> {
    let log_dir = run_dir.join("logs");
    fs::create_dir_all(&log_dir)
        .with_context(|| format!("failed to create {}", log_dir.display()))?;

    let oc = Opencode::start(ws.worktree(), run_dir, cfg).await?;
    let main_session = oc
        .new_session(AgentRole::Main)
        .await
        .context("failed to create main agent session")?;
    record.main_session = Some(main_session.clone());
    touch_save(record, run_dir)?;

    if let Some(reason) = cost_limit_reached(record, cfg) {
        return Ok(Outcome::Escalated { reason });
    }

    let prompt = handoff::main_prompt(task, plan_doc);
    let (main_plan, usage): (MainPlan, Usage) = oc
        .turn(&main_session, &prompt)
        .await
        .context("main agent turn failed")?;
    record.totals.add(&usage);
    record.main_plan = Some(main_plan.clone());
    record.main_usage = Some(usage);
    touch_save(record, run_dir)?;

    if main_plan.teams.is_empty() {
        return Ok(Outcome::Escalated {
            reason: "main agent returned no sub-teams".to_string(),
        });
    }

    let mut final_outcome = Outcome::Approved;
    for (index, team_task) in main_plan.teams.iter().enumerate() {
        if let Some(reason) = cost_limit_reached(record, cfg) {
            final_outcome = Outcome::Escalated { reason };
            break;
        }

        let path = vec![index];
        let team_id = format!("{}", index + 1);
        record.teams.push(TeamRecord::new(
            team_id,
            team_task.title.clone(),
            team_task.task.clone(),
            0,
        ));
        touch_save(record, run_dir)?;

        let team_outcome =
            run_team(record, &oc, cfg, ws, run_dir, task, plan_doc, &path, 0).await?;
        if !team_outcome.is_approved() {
            final_outcome = team_outcome;
            break;
        }
    }

    Ok(final_outcome)
}

#[allow(clippy::too_many_arguments)]
async fn run_team(
    record: &mut RunRecord,
    oc: &Opencode,
    cfg: &Config,
    ws: &Workspace,
    run_dir: &Path,
    root_task: &str,
    plan_doc: Option<&str>,
    path: &[usize],
    depth: u32,
) -> Result<Outcome> {
    let (team_id, team_task) = {
        let team = team_at(record, path);
        (
            team.team_id.clone(),
            TeamTask {
                title: team.title.clone(),
                task: team.task.clone(),
            },
        )
    };

    if let Some(reason) = cost_limit_reached(record, cfg) {
        return finish_team(record, path, Outcome::Escalated { reason }, run_dir);
    }

    // 1. Plan this team's work.
    let planner_session = oc
        .new_session(AgentRole::Planner)
        .await
        .with_context(|| format!("failed to create planner session for team {team_id}"))?;
    team_mut(record, path).planner_session = Some(planner_session.clone());
    touch_save(record, run_dir)?;

    let prompt =
        handoff::planner_prompt(root_task, &team_task, plan_doc, depth, cfg.limits.max_depth);
    let (plan, usage): (TeamPlan, Usage) = oc
        .turn(&planner_session, &prompt)
        .await
        .with_context(|| format!("planner turn failed for team {team_id}"))?;
    record.totals.add(&usage);
    {
        let team = team_mut(record, path);
        team.plan = Some(plan.clone());
        team.planner_usage = Some(usage);
    }
    touch_save(record, run_dir)?;

    // 2. Optionally run nested sub-sub-teams sequentially.
    let mut child_summaries = Vec::new();
    let should_delegate =
        plan.use_subteams && !plan.subtasks.is_empty() && depth < cfg.limits.max_depth;
    if should_delegate {
        for (index, subtask) in plan.subtasks.iter().enumerate() {
            if let Some(reason) = cost_limit_reached(record, cfg) {
                return finish_team(record, path, Outcome::Escalated { reason }, run_dir);
            }

            let mut child_path = path.to_vec();
            child_path.push(index);
            let parent_id = team_at(record, path).team_id.clone();
            let child_id = format!("{}.{}", parent_id, index + 1);
            team_mut(record, path).children.push(TeamRecord::new(
                child_id,
                subtask.title.clone(),
                subtask.task.clone(),
                depth + 1,
            ));
            touch_save(record, run_dir)?;

            let child_outcome = Box::pin(run_team(
                record,
                oc,
                cfg,
                ws,
                run_dir,
                root_task,
                None,
                &child_path,
                depth + 1,
            ))
            .await?;

            if !child_outcome.is_approved() {
                let child_id = team_at(record, &child_path).team_id.clone();
                let reason = match child_outcome {
                    Outcome::Escalated { reason } => {
                        format!("sub-team {child_id} escalated: {reason}")
                    }
                    Outcome::Approved => unreachable!("checked above"),
                };
                return finish_team(record, path, Outcome::Escalated { reason }, run_dir);
            }

            child_summaries.push(team_summary(record, &child_path));
        }
    }

    // 3. Implement and review loop for this team.
    if let Some(reason) = cost_limit_reached(record, cfg) {
        return finish_team(record, path, Outcome::Escalated { reason }, run_dir);
    }
    let implementer_session = oc
        .new_session(AgentRole::Implementer)
        .await
        .with_context(|| format!("failed to create implementer session for team {team_id}"))?;
    team_mut(record, path).implementer_session = Some(implementer_session.clone());
    touch_save(record, run_dir)?;

    let checks_log_dir = run_dir.join("logs").join(format!("team-{team_id}"));
    let mut feedback = String::new();
    let mut past: Vec<Finding> = Vec::new();

    for round in 1..=cfg.limits.max_rounds {
        if let Some(reason) = cost_limit_reached(record, cfg) {
            return finish_team(record, path, Outcome::Escalated { reason }, run_dir);
        }

        team_mut(record, path).rounds.push(RoundRecord::new(round));

        let prompt =
            handoff::implement_prompt(&team_task, &plan, &child_summaries, &feedback, &past);
        let (implemented, usage): (Implemented, Usage) = oc
            .turn(&implementer_session, &prompt)
            .await
            .with_context(|| format!("implementer turn failed for team {team_id} round {round}"))?;
        record.totals.add(&usage);
        {
            let team = team_mut(record, path);
            let rr = team.rounds.last_mut().expect("round just pushed");
            rr.implemented = Some(implemented.clone());
            rr.implementer_usage = Some(usage);
        }
        touch_save(record, run_dir)?;

        let commit = ws
            .commit(round)
            .with_context(|| format!("failed to commit team {team_id} round {round}"))?;
        team_mut(record, path)
            .rounds
            .last_mut()
            .expect("round exists")
            .commit = Some(commit);
        touch_save(record, run_dir)?;

        let checks = ws
            .run_checks(&cfg.checks.commands, round, &checks_log_dir)
            .await
            .with_context(|| format!("failed to run checks for team {team_id} round {round}"))?;
        team_mut(record, path)
            .rounds
            .last_mut()
            .expect("round exists")
            .checks = Some(CheckSummary {
            passed: checks.passed,
            output: checks.output.clone(),
        });
        touch_save(record, run_dir)?;

        if !checks.passed {
            feedback = checks.output;
            continue;
        }

        if let Some(reason) = cost_limit_reached(record, cfg) {
            return finish_team(record, path, Outcome::Escalated { reason }, run_dir);
        }

        let reviewer_session = oc.new_session(AgentRole::Reviewer).await.with_context(|| {
            format!("failed to create reviewer session for team {team_id} round {round}")
        })?;
        team_mut(record, path)
            .rounds
            .last_mut()
            .expect("round exists")
            .reviewer_session = Some(reviewer_session.clone());
        touch_save(record, run_dir)?;

        let diff = ws
            .diff_from_base()
            .with_context(|| format!("failed to compute diff for team {team_id} round {round}"))?;
        let prompt = handoff::review_prompt(&team_task, &plan, &diff, &implemented, &past);
        let (review, usage): (Review, Usage) = oc
            .turn(&reviewer_session, &prompt)
            .await
            .with_context(|| format!("reviewer turn failed for team {team_id} round {round}"))?;
        record.totals.add(&usage);
        {
            let rr = team_mut(record, path)
                .rounds
                .last_mut()
                .expect("round exists");
            rr.review = Some(review.clone());
            rr.reviewer_usage = Some(usage);
        }
        touch_save(record, run_dir)?;

        if review.is_approved() {
            return finish_team(record, path, Outcome::Approved, run_dir);
        }

        feedback = handoff::render_findings(&review.findings);
        past.extend(review.findings);
    }

    let reason = format!(
        "max_rounds ({}) reached without approval for sub-team {team_id}",
        cfg.limits.max_rounds
    );
    finish_team(record, path, Outcome::Escalated { reason }, run_dir)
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

fn finish_team(
    record: &mut RunRecord,
    path: &[usize],
    outcome: Outcome,
    run_dir: &Path,
) -> Result<Outcome> {
    team_mut(record, path).outcome = Some(outcome.clone());
    touch_save(record, run_dir)?;
    Ok(outcome)
}

fn touch_save(record: &mut RunRecord, run_dir: &Path) -> Result<()> {
    record.updated_at_ms = now_ms();
    save_run(run_dir, record)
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

fn cost_limit_reached(record: &RunRecord, cfg: &Config) -> Option<String> {
    if record.totals.cost_usd >= cfg.limits.max_usd {
        Some(format!(
            "max_usd ({:.4}) reached (spent ${:.4})",
            cfg.limits.max_usd, record.totals.cost_usd
        ))
    } else {
        None
    }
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

    #[test]
    fn outcome_serializes_with_status_tag() {
        let approved = serde_json::to_value(Outcome::Approved).unwrap();
        assert_eq!(approved["status"], "approved");

        let escalated = serde_json::to_value(Outcome::Escalated {
            reason: "max rounds".into(),
        })
        .unwrap();
        assert_eq!(escalated["status"], "escalated");
        assert_eq!(escalated["reason"], "max rounds");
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
        let record = RunRecord {
            run_id: "run-test".into(),
            task: "do it".into(),
            plan_doc: None,
            repo: PathBuf::from("/tmp/repo"),
            run_dir: dir.path().to_path_buf(),
            worktree: dir.path().join("worktree"),
            base_commit: "abc".into(),
            branch: "helm/run-test".into(),
            limits: Limits {
                max_rounds: 1,
                max_usd: 1.0,
                max_depth: 2,
            },
            main_session: Some("ses_main".into()),
            main_plan: None,
            main_usage: None,
            teams: Vec::new(),
            totals: Usage::default(),
            outcome: None,
            started_at_ms: 1,
            updated_at_ms: 1,
        };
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
        let mut record = RunRecord {
            run_id: "r".into(),
            task: "t".into(),
            plan_doc: None,
            repo: PathBuf::new(),
            run_dir: PathBuf::new(),
            worktree: PathBuf::new(),
            base_commit: "abc".into(),
            branch: "b".into(),
            limits: Limits {
                max_rounds: 1,
                max_usd: 1.0,
                max_depth: 2,
            },
            main_session: None,
            main_plan: None,
            main_usage: None,
            teams: vec![TeamRecord::new("1".into(), "root".into(), "do".into(), 0)],
            totals: Usage::default(),
            outcome: None,
            started_at_ms: 1,
            updated_at_ms: 1,
        };
        record.teams[0].children.push(TeamRecord::new(
            "1.1".into(),
            "child".into(),
            "do child".into(),
            1,
        ));
        record.teams[0].children[0].children.push(TeamRecord::new(
            "1.1.1".into(),
            "grandchild".into(),
            "do grandchild".into(),
            2,
        ));
        assert_eq!(team_at(&record, &[0, 0, 0]).team_id, "1.1.1");
        team_mut(&mut record, &[0, 0]).title = "renamed".into();
        assert_eq!(team_at(&record, &[0, 0]).title, "renamed");
    }
}
