//! Handoff JSON types and prompt builders for the main -> sub-team loop.

use anyhow::{Result, anyhow};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// What the main agent hands back: the list of sub-teams to run.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct MainPlan {
    pub summary: String,
    /// True for small, single-module, well-scoped tasks: skip planner and
    /// reviewer unless checks fail or the diff exceeds configured thresholds.
    pub fast_path: bool,
    pub teams: Vec<TeamTask>,
}

/// What the main agent hands back when a sub-team freezes and is reported to it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct MainReport {
    pub summary: String,
    pub decisions: Vec<String>,
    pub next_steps: Vec<String>,
}

/// What the cheap triage agent hands back after attempting to rescue a frozen team.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct TriageReport {
    pub summary: String,
    pub decisions: Vec<String>,
    pub changed: bool,
}

/// A unit of work assigned to a sub-team by the main agent or a parent planner.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct TeamTask {
    /// Unique id among siblings; referenced by other siblings' `depends_on`.
    pub id: String,
    pub title: String,
    pub task: String,
    /// Ids of sibling tasks whose changes must be merged before this team starts.
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// What a sub-team's planner hands back.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct TeamPlan {
    pub summary: String,
    pub steps: Vec<String>,
    /// Exact repo-relative files/directories this plan will create or change.
    #[serde(default)]
    pub placement: Vec<String>,
    pub decisions: Vec<String>,
    pub use_subteams: bool,
    pub subtasks: Vec<TeamTask>,
}

/// What the implementer hands back after finishing a round.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Implemented {
    pub summary: String,
    pub decisions: Vec<String>,
    pub unsure: Vec<String>,
}

/// What the reviewer hands back after reading the diff.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Review {
    pub findings: Vec<Finding>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Finding {
    pub file: String,
    pub problem: String,
    pub blocking: bool,
}

impl Review {
    /// Approved when no finding is blocking.
    pub fn is_approved(&self) -> bool {
        !self.findings.iter().any(|f| f.blocking)
    }
}

/// The main agent's system prompt, including the MainPlan and MainReport JSON schemas.
pub fn main_system_prompt() -> Result<String> {
    let plan_schema = schema_text::<MainPlan>()?;
    let report_schema = schema_text::<MainReport>()?;
    Ok(format!(
        r#"You are the main agent in an automated multi-model coding system. The user gives you a task; you split it into parallel sub-teams. Each sub-team has its own planner, implementer, and reviewer, and works in its own git worktree branched from the run's base. Approved sub-teams are merged back by Helm.

Also set `fast_path`: DEFAULT TO true for a small, single-feature, single-module, well-scoped task (including adding a feature to one existing module plus tests/docs), where the expected production-code diff is small. Set false for multi-module/cross-cutting work, new systems spanning several modules, architectural changes, ambiguous tasks, or large work. A fast-path run skips the planner and lets the implementer plan inline, runs checks, and skips reviewer unless checks fail or the actual diff exceeds thresholds. When `fast_path` is true, `teams` must contain exactly one team.

Decide how many sub-teams to use. DEFAULT TO EXACTLY ONE sub-team. Create multiple sub-teams ONLY when the task is genuinely too big for a single sub-team (e.g. several large, clearly independent workstreams that would overwhelm one context). Small and medium tasks, including a single feature with several modules, should be ONE team. Never split work just to add parallelism. Give each team a short unique `id`, a short title, and a self-contained task description. Keep teams focused and avoid overlapping work.

For every module team, put exact repo-relative target files/directories into the planner's `placement` field when planning, and strongly prefer the repository's documented layout (for example feature modules under `src/modules/<name>/`) over ad-hoc new directories. Do not place feature modules under generic `src/lib/` unless the repo documents that.

Dependencies matter: set `depends_on` to the ids of sibling teams whose output must exist first. Independent module teams can run in parallel with empty `depends_on`; an integration/wiring/test team MUST depend on every module team it imports or calls. Helm runs ready teams in parallel, merges approved teams, then starts dependent teams from the updated merged worktree. Respect the repository's documented module layout and conventions when assigning work.

If the user provides a plan document, do NOT redesign or replace it. Split the plan into sub-teams and copy the relevant plan portion, constraints, and acceptance criteria into each TeamTask.task. Each sub-team planner will review its part and fill in any gaps.

Do not do implementation work yourself. Do not ask questions. You may inspect the repository read-only to judge the scale of the task.

On the first turn, reply with ONLY a JSON object matching this JSON schema (MainPlan):

```json
{plan_schema}
```

If Helm sends you a report that one or more sub-teams froze, summarize what happened, the key decisions, and concrete next steps. On that turn reply with ONLY a JSON object matching this JSON schema (MainReport):

```json
{report_schema}
```
"#
    ))
}

/// The planner agent's system prompt, including the TeamPlan JSON schema.
pub fn planner_system_prompt() -> Result<String> {
    let schema = schema_text::<TeamPlan>()?;
    Ok(format!(
        r#"You are the planner for a sub-team in an automated multi-model coding system. You receive one task assigned by the main agent (or by a parent team's planner). The team's implementer and reviewer will run a fix/review loop after you finish.

Review the assigned task and, if it contains a portion of a user-provided plan, go through that part and add any missing details or gaps without discarding or contradicting the user's plan. Do not expect the whole plan document here; the main agent gives you only your team's slice. Produce a concrete plan: summary, ordered steps, explicit `placement` (exact repo-relative file paths/dirs for new/changed files, strictly following the repository's documented directory layout), and key decisions. Never put a feature module under a generic directory when the repo has a documented feature-module location.

Decide whether this team should delegate work to sub-sub-teams. DEFAULT TO `use_subteams: false`. Set it to true ONLY when the assigned work is genuinely too big for this single team and splits cleanly into independent pieces, and the prompt says delegation levels remain. Then fill `subtasks` with self-contained tasks, each with a unique `id` and `depends_on` listing sibling ids whose changes must be merged first (integration sub-tasks must depend on the module sub-tasks they use). Otherwise set `use_subteams` to false and leave `subtasks` empty. Follow the repository's documented module layout and helper conventions.

Do not edit files. Do not ask questions. You may inspect the repository read-only.

When you are finished, reply with ONLY a JSON object matching this JSON schema (no markdown, no prose before or after):

```json
{schema}
```
"#
    ))
}

/// The implementer's system prompt, including the Implemented JSON schema.
pub fn implementer_system_prompt() -> Result<String> {
    let schema = schema_text::<Implemented>()?;
    Ok(format!(
        r#"You are the implementer agent in an automated "plan -> implement -> checks -> review" loop working in a git worktree of the user's repository.

Make focused changes using the tools available to you:
- Read the relevant code before editing it, and keep changes minimal and consistent with the existing style.
- Follow the team plan and the completed sub-team summaries you are given.
- Follow the repository's documented layout and conventions (module directories, storage repositories, shared validation/serialization/logging helpers). Do not create parallel duplicate helpers or restructure other teams' files.
- Start with a tiny inline plan (3-5 lines in your reasoning/decisions), then edit immediately in the same turn; do not spend a separate turn restating the task.
- Avoid placeholder values (`system`, `null`, `unknown`) when real entity context exists; keep test-only or unbounded in-memory defaults out of production bootstrap; do not couple generic infrastructure to feature-specific defaults.
- If you add or change an HTTP route, CLI flag, environment variable, or public API/export, update README.md or existing public API docs in the same change.
- Do not ask questions. Do not spawn subagents. Just do the work.
- Do not commit; the harness handles git.

When you are finished, reply with ONLY a JSON object matching this JSON schema (no markdown, no prose before or after):

```json
{schema}
```
"#
    ))
}

/// The reviewer's system prompt, including the Review JSON schema.
pub fn reviewer_system_prompt() -> Result<String> {
    let schema = schema_text::<Review>()?;
    Ok(format!(
        r#"You are the reviewer in an automated plan -> implement -> checks -> review loop, running in a fresh session.

Read the repository read-only and judge the provided diff against the sub-team task and plan. Focus on:
- correctness and blocking bugs,
- gaps against the stated requirements and plan,
- regressions in existing behavior.

Set `blocking: true` only for issues that MUST be fixed before approval (broken behavior, wrong results, missed requirements). Do not mark style nits or preferences as blocking; use blocking: false for those.

Always check these concrete quality gates and mark violations blocking:
1. Placement: every new/changed file must match the repository's documented directory layout and the team plan's `placement`; reject new feature files placed outside documented module directories (e.g. a feature module dumped into `src/lib/`).
2. Placeholder values: does any new audit/notification/domain record hardcode placeholder values (`system`, `null`, `unknown`) when real entity context (user/order/actor) exists?
3. Bootstrap defaults: does `createApp`/bootstrap wire test-only or unbounded in-memory defaults into production paths instead of making them injectable/opt-in?
4. Infrastructure coupling: are generic infrastructure files (e.g. `JsonStore`) coupled to feature-specific collection defaults?
5. Public docs: whenever the diff adds or changes an HTTP route, CLI flag, environment variable, or public API/export, README.md or existing public API docs must be updated in the same diff. Do not treat internal agent docs as a substitute for user-facing README/public docs. Reject if missing.

When finished, reply with ONLY a JSON object matching this JSON schema (no markdown, no prose before or after):

```json
{schema}
```
"#
    ))
}

/// The cheap triage agent's system prompt. It gets one focused attempt to rescue
/// a frozen sub-team before the failure is escalated to the main agent.
pub fn triage_system_prompt() -> Result<String> {
    let schema = schema_text::<TriageReport>()?;
    Ok(format!(
        r#"You are the triage agent in an automated multi-model coding system. A sub-team has frozen and you get ONE cheap recovery attempt before the failure is escalated to the expensive main agent.

Inspect the team's worktree, diagnose why it failed from the provided reason, reviewer findings, and check output, then make the smallest safe fix that addresses the root cause. Do not restructure unrelated files or delete other teams' modules, do not ask questions, and do not commit; the harness commits and re-runs checks/review for you.

Follow the repository's documented module layout and shared helper conventions. If you cannot confidently fix the issue, make no changes and explain why in the summary.

When finished, reply with ONLY a JSON object matching this JSON schema (no markdown, no prose before or after):

```json
{schema}
```
"#
    ))
}

/// The main agent's user prompt.
pub fn main_prompt(task: &str, plan_doc: Option<&str>) -> String {
    let plan_section = match plan_doc {
        Some(plan) if !plan.trim().is_empty() => format!(
            "The user provided the plan document below. Split it into sub-teams without redesigning it; copy the relevant plan parts into each team's task.\n\n```markdown\n{plan}\n```"
        ),
        _ => "None. Decide how many sub-teams are needed from the scale of the task and assign each a clear task.".to_string(),
    };
    format!(
        r#"# User task

{task}

## User-provided plan document

{plan_section}

Reply with the MainPlan JSON handoff only, nothing else."#
    )
}

/// The main agent's prompt when reporting frozen sub-teams back to it.
pub fn main_freeze_prompt(report_markdown: &str) -> String {
    format!(
        r#"# Frozen sub-team report

{report_markdown}

The run has stopped. Summarize what happened and suggest next steps. Reply with the MainReport JSON handoff only, nothing else."#
    )
}

/// User prompt for the cheap triage attempt on a frozen sub-team.
pub fn triage_prompt(
    team_task: &TeamTask,
    plan: &TeamPlan,
    reason: &str,
    findings: &[Finding],
    checks_output: Option<&str>,
) -> String {
    let plan = render_plan(plan);
    let findings = render_findings(findings);
    let checks = match checks_output {
        Some(output) if !output.trim().is_empty() => {
            format!("```\n{}\n```", output.trim())
        }
        _ => "None.".to_string(),
    };
    format!(
        r#"# Frozen sub-team task

**{}**

{}

## Team plan

{plan}

## Freeze reason

{reason}

## Reviewer findings

{findings}

## Recent check output

{checks}

Diagnose the problem and make the smallest safe fix in this worktree. Results will be committed, checks re-run, and a fresh reviewer will verify. Reply with the TriageReport JSON handoff only, nothing else."#,
        team_task.title, team_task.task
    )
}

/// The planner's user prompt for a sub-team. Only this team's task slice is
/// included, not the full user plan document.
pub fn planner_prompt(root_task: &str, team_task: &TeamTask, depth: u32, max_depth: u32) -> String {
    let remaining = max_depth.saturating_sub(depth);
    format!(
        r#"# Root task

{root_task}

## Assigned sub-team task

The main agent has already split the user's task/plan; this is your team's part. If it contains plan details, go through them and fill any gaps without contradicting them.

**{}**

{}

## Delegation depth

Current depth: {depth}. Maximum depth: {max_depth}. Remaining delegation levels: {remaining}.
If remaining delegation levels is 0 you must set `use_subteams` to false and leave `subtasks` empty.

Reply with the TeamPlan JSON handoff only, nothing else."#,
        team_task.title, team_task.task
    )
}

/// The implementer's user prompt for a round.
pub fn implement_prompt(
    team_task: &TeamTask,
    plan: &TeamPlan,
    child_summaries: &[String],
    feedback: &str,
    past: &[Finding],
) -> String {
    let feedback = if feedback.trim().is_empty() {
        "None. This is the first round."
    } else {
        feedback
    };
    let plan = render_plan(plan);
    let children = if child_summaries.is_empty() {
        "None.".to_string()
    } else {
        child_summaries
            .iter()
            .map(|summary| format!("- {summary}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let past = render_findings(past);
    format!(
        r#"# Sub-team task

**{}**

{}

## Team plan

{plan}

## Completed sub-teams

{children}

## Feedback from previous round

{feedback}

## Previous reviewer findings

{past}

Make the changes now. When you are done, reply with the Implemented JSON handoff only, nothing else."#,
        team_task.title, team_task.task
    )
}

/// The reviewer's user prompt for a round.
pub fn review_prompt(
    team_task: &TeamTask,
    plan: &TeamPlan,
    diff: &str,
    done: &Implemented,
    past: &[Finding],
) -> String {
    let handoff = serde_json::to_string(done).unwrap_or_else(|_| "{}".to_string());
    let plan = render_plan(plan);
    let past = render_findings(past);
    format!(
        r#"# Sub-team task

**{}**

{}

## Team plan

{plan}

## Implementer handoff

```json
{handoff}
```

## Diff from base commit

```diff
{diff}
```

## Previous reviewer findings

{past}

Review the diff against the task and plan, then reply with the Review JSON only, nothing else."#,
        team_task.title, team_task.task
    )
}

fn render_plan(plan: &TeamPlan) -> String {
    let mut out = String::new();
    out.push_str(&format!("Summary: {}\n", plan.summary));
    if plan.steps.is_empty() {
        out.push_str("Steps:\n- None.\n");
    } else {
        out.push_str("Steps:\n");
        for step in &plan.steps {
            out.push_str(&format!("- {step}\n"));
        }
    }
    if !plan.placement.is_empty() {
        out.push_str("Placement (required repo-relative paths):\n");
        for path in &plan.placement {
            out.push_str(&format!("- {path}\n"));
        }
    }
    if !plan.decisions.is_empty() {
        out.push_str("Decisions:\n");
        for decision in &plan.decisions {
            out.push_str(&format!("- {decision}\n"));
        }
    }
    if plan.use_subteams && !plan.subtasks.is_empty() {
        out.push_str("Delegated sub-sub-teams:\n");
        for subtask in &plan.subtasks {
            out.push_str(&format!("- {}: {}\n", subtask.title, subtask.task));
        }
    }
    out.trim_end().to_string()
}

/// Render findings as a markdown bullet list, or "None." when empty.
pub fn render_findings(findings: &[Finding]) -> String {
    if findings.is_empty() {
        return "None.".to_string();
    }
    findings
        .iter()
        .map(|f| {
            let tag = if f.blocking {
                "blocking"
            } else {
                "non-blocking"
            };
            format!("- [{tag}] {}: {}", f.file, f.problem)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn schema_text<T: JsonSchema>() -> Result<String> {
    let schema = schemars::schema_for!(T);
    // Compact JSON keeps the repeated schema tokens in agent prompts smaller.
    Ok(serde_json::to_string(&schema)?)
}

/// Parse a JSON value out of model output, tolerating markdown fences and prose.
pub fn parse_json<T: DeserializeOwned>(text: &str) -> Result<T> {
    let trimmed = text.trim();
    let stripped = strip_code_fence(trimmed);

    if let Ok(v) = serde_json::from_str::<T>(stripped) {
        return Ok(v);
    }

    // Fall back to the outermost {...} substring.
    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}')) {
        if start <= end {
            if let Ok(v) = serde_json::from_str::<T>(&stripped[start..=end]) {
                return Ok(v);
            }
        }
    }

    Err(anyhow!(
        "failed to parse JSON from model output: {}",
        preview(trimmed)
    ))
}

/// Strip a wrapping ``` / ```json fence if present.
fn strip_code_fence(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("```") else {
        return text;
    };
    // Drop the language tag on the opening line, if any.
    let (rest, single_line) = match rest.split_once('\n') {
        Some((lang, body)) if lang.trim().is_empty() || !lang.trim().contains('`') => (body, false),
        Some(_) => return text,
        None => (rest, true),
    };
    let Some(inner) = rest.trim_end().strip_suffix("```") else {
        return text;
    };
    let inner = inner.trim();
    if single_line {
        // Single-line form: "```json {...} ```".
        if let Some(after) = inner.strip_prefix("json") {
            if after.starts_with(char::is_whitespace) {
                return after.trim();
            }
        }
    }
    inner
}

/// Short, char-boundary-safe preview of text for error messages.
fn preview(text: &str) -> String {
    const MAX: usize = 120;
    let mut end = MAX.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    if end == text.len() {
        format!("{text:?}")
    } else {
        format!("{:?}...", &text[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> TeamTask {
        TeamTask {
            id: "parser".into(),
            title: "Fix parser".into(),
            task: "Fix the parser bug in src/parser.rs".into(),
            depends_on: vec![],
        }
    }

    fn plan() -> TeamPlan {
        TeamPlan {
            summary: "fix it".into(),
            steps: vec!["find bug".into(), "fix bug".into()],
            placement: vec!["src/modules/parser/".into()],
            decisions: vec!["keep API stable".into()],
            use_subteams: false,
            subtasks: vec![],
        }
    }

    #[test]
    fn parse_plain_json() {
        let v: Review = parse_json(r#"{"findings": []}"#).expect("plain");
        assert!(v.is_approved());
    }

    #[test]
    fn parse_fenced_json() {
        let v: Review = parse_json("```json\n{\"findings\": []}\n```").expect("fenced");
        assert!(v.findings.is_empty());
        let v: Review = parse_json("```\n{\"findings\": []}\n```").expect("plain fence");
        assert!(v.is_approved());
    }

    #[test]
    fn parse_json_surrounded_by_prose() {
        let text = "Here is my review:\n{\"findings\":[{\"file\":\"a.rs\",\"problem\":\"boom\",\"blocking\":true}]}\nHope that helps.";
        let v: Review = parse_json(text).expect("prose");
        assert!(!v.is_approved());
        assert_eq!(v.findings[0].file, "a.rs");
    }

    #[test]
    fn parse_failure_returns_error() {
        let err = parse_json::<Review>("this is not json at all").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("failed to parse JSON"));
        assert!(msg.len() < 300, "preview should be short: {msg}");
    }

    #[test]
    fn parse_failure_does_not_dump_huge_text() {
        let big = format!("{} not json", "x".repeat(10_000));
        let err = parse_json::<Review>(&big).unwrap_err();
        assert!(err.to_string().len() < 300);
    }

    #[test]
    fn parses_main_and_team_plans() {
        let main: MainPlan = parse_json(
            r#"{"summary":"two parts","fast_path":false,"teams":[{"id":"a","title":"a","task":"do a","depends_on":[]}]}"#,
        )
        .expect("main plan");
        assert_eq!(main.teams.len(), 1);
        let team: TeamPlan = parse_json(
            r#"{"summary":"s","steps":["x"],"placement":["src/modules/x/"],"decisions":[],"use_subteams":true,"subtasks":[{"id":"t","title":"t","task":"d","depends_on":["a"]}]}"#,
        )
        .expect("team plan");
        assert!(team.use_subteams);
        assert_eq!(team.subtasks[0].title, "t");
        assert_eq!(team.subtasks[0].depends_on, vec!["a"]);
        assert_eq!(team.placement, vec!["src/modules/x/"]);
    }

    #[test]
    fn is_approved_blocking_vs_not() {
        let non_blocking = Finding {
            file: "a.rs".into(),
            problem: "nit".into(),
            blocking: false,
        };
        let blocking = Finding {
            file: "b.rs".into(),
            problem: "bug".into(),
            blocking: true,
        };
        assert!(Review { findings: vec![] }.is_approved());
        assert!(
            Review {
                findings: vec![non_blocking.clone()]
            }
            .is_approved()
        );
        assert!(
            !Review {
                findings: vec![non_blocking, blocking]
            }
            .is_approved()
        );
    }

    #[test]
    fn render_findings_content() {
        assert_eq!(render_findings(&[]), "None.");
        let findings = vec![
            Finding {
                file: "src/lib.rs".into(),
                problem: "off-by-one".into(),
                blocking: true,
            },
            Finding {
                file: "src/main.rs".into(),
                problem: "rename variable".into(),
                blocking: false,
            },
        ];
        let out = render_findings(&findings);
        assert_eq!(
            out,
            "- [blocking] src/lib.rs: off-by-one\n- [non-blocking] src/main.rs: rename variable"
        );
    }

    #[test]
    fn system_prompts_embed_schemas() {
        let main = main_system_prompt().expect("main prompt");
        assert!(main.contains("MainPlan"));
        assert!(main.contains("plan document"));
        assert!(main.contains("\"teams\""));

        let planner = planner_system_prompt().expect("planner prompt");
        assert!(planner.contains("TeamPlan"));
        assert!(planner.contains("use_subteams"));

        let sys = implementer_system_prompt().expect("prompt");
        assert!(sys.contains("implementer"));
        assert!(sys.contains("\"summary\""));

        let sys = reviewer_system_prompt().expect("prompt");
        assert!(sys.contains("reviewer"));
        assert!(sys.contains("\"findings\""));

        let triage_sys = triage_system_prompt().expect("triage prompt");
        assert!(triage_sys.contains("triage"));
        assert!(triage_sys.contains("TriageReport"));
    }

    #[test]
    fn prompts_contain_required_sections() {
        let main = main_prompt("do the thing", None);
        assert!(main.contains("# User task"));
        assert!(main.contains("do the thing"));
        assert!(main.contains("None. Decide how many sub-teams"));

        let main_with_plan = main_prompt("do the thing", Some("1. first part\n2. second part"));
        assert!(main_with_plan.contains("1. first part"));
        assert!(main_with_plan.contains("plan document"));

        let freeze = main_freeze_prompt("Sub-team 1 failed");
        assert!(freeze.contains("Sub-team 1 failed"));
        assert!(freeze.contains("MainReport"));
        let sys = main_system_prompt().expect("main prompt");
        assert!(sys.contains("MainReport"));

        let planner = planner_prompt("root", &task(), 1, 2);
        assert!(planner.contains("Fix parser"));
        assert!(planner.contains("Current depth: 1"));
        assert!(planner.contains("Remaining delegation levels: 1"));

        let planner_at_leaf = planner_prompt("root", &task(), 0, 0);
        assert!(planner_at_leaf.contains("Remaining delegation levels: 0"));

        let p = implement_prompt(&task(), &plan(), &[], "", &[]);
        assert!(p.contains("# Sub-team task"));
        assert!(p.contains("None. This is the first round."));
        assert!(p.contains("find bug"));
        assert!(p.contains("None."));

        let p = implement_prompt(
            &task(),
            &plan(),
            &["child: fixed".into()],
            "fix the bug",
            &[],
        );
        assert!(p.contains("child: fixed"));
        assert!(p.contains("fix the bug"));

        let done = Implemented {
            summary: "done".into(),
            decisions: vec!["a".into()],
            unsure: vec![],
        };
        let p = review_prompt(&task(), &plan(), "diff --git a b", &done, &[]);
        assert!(p.contains("## Team plan"));
        assert!(p.contains("## Implementer handoff"));
        assert!(p.contains("```json"));
        assert!(p.contains("diff --git a b"));
        assert!(p.contains("```diff"));
        assert!(p.contains("None."));

        let triage = triage_prompt(&task(), &plan(), "checks failed", &[], Some("boom"));
        assert!(triage.contains("Freeze reason"));
        assert!(triage.contains("checks failed"));
        assert!(triage.contains("boom"));
    }
}
