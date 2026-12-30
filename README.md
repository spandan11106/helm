# helm

Controlled multi-model coding loops, written in Rust.

Helm runs a coding task as a hierarchy of OpenCode sessions:

```
main agent -> splits task into parallel sub-teams
  sub-team (own worktree) -> planner -> (optional parallel sub-sub-teams)
                           -> implementer -> checks -> reviewer -> approved / retry
```

Each role can use a different model. Each sub-team works in its own git worktree
and branch forked from its parent's current commit, so parallel teams do not
collide. Approved sub-teams are merged back into the parent worktree in order.
If a sub-team cannot finish, it is **frozen**: its worktree, branch, and session
state are preserved, sibling teams stop, and a report is sent back to the main
agent. The implementer keeps one session across rounds; each reviewer round gets
a fresh session. Helm runs checks itself and records plans, handoffs, commits,
tokens, and cost for every step.

## Requirements

- Linux (Arch and NixOS are the supported targets)
- `git`
- OpenCode **2.2.1** on `PATH`, or set `HELM_OPENCODE_BIN=/path/to/opencode`
- Rust to build from source

## Build

```bash
cargo build --release
```

On NixOS:

```bash
nix shell nixpkgs#cargo nixpkgs#rustc -c cargo build --release
```

## Usage

Create a `helm.toml` in the repository you want Helm to work on (see
`helm.toml.example`):

```toml
[limits]
max_rounds = 3
max_depth = 2
max_teams = 12
max_parallel_turns = 4
turn_timeout_secs = 900
escalate_after_failed_rounds = 1
fast_path = true
fast_path_max_files = 5
fast_path_max_changed_lines = 250

[roles.main]
model = "deepseek/deepseek-flash"

[roles.planner]
model = "deepseek/deepseek-flash"

[roles.implementer]
model = "deepseek/deepseek-flash"
escalation_model = "deepseek/deepseek-v4-pro"

[roles.reviewer]
model = "deepseek/deepseek-flash"
escalation_model = "deepseek/deepseek-v4-pro"

[roles.triage]
model = "deepseek/deepseek-flash"

[checks]
commands = ["cargo build", "cargo test"]
```

Models are any `provider/model` listed by `opencode models`. The default
configuration uses `deepseek/deepseek-flash` for every role, with
`deepseek/deepseek-v4-pro` as the optional escalation model; change any role's
model to use a different one. Each role also
accepts an optional `steps` limit (OpenCode tool-loop cap); Helm uses
role-specific defaults when omitted. There is no cost cap — Helm tracks cost so
you can compare it against a single expensive agent, and uses cheap models,
loops, limits, and escalation to keep the total down.

Cost-reducing behavior built in:

- per-role OpenCode `steps` caps and tool restrictions (no web, no subagents, no
  external directories, no `.env` reads, no MCP/plugins)
- parallel turn concurrency limit (`max_parallel_turns`) and total team limit
  (`max_teams`)
- turn timeouts; interrupts in-flight sibling sessions when a team freezes
- model escalation is failure-based: roles start on cheap models and switch to
  `escalation_model` only after `escalate_after_failed_rounds` failed rounds
  (when configured)
- before a frozen sub-team is escalated to the main agent, a cheap `triage`
  agent gets one attempt to diagnose/fix it; if triage fails, the main agent
  receives the freeze report
- fast path for small single-team tasks: skip the planner and give the
  implementer a tiny inline plan; if checks pass and the diff is within
  `fast_path_max_files`/`fast_path_max_changed_lines`, approve without a
  reviewer call; checks failures or larger diffs escalate to review
- reviewer quality gates cover documented module placement, placeholder values,
  test-only/unbounded bootstrap defaults, infrastructure coupling, and
  README/public API docs updates for new routes/APIs
- incremental reviewer diffs after round 1, capped findings history, truncated
  check feedback, and compact JSON schemas
- early freeze on no-progress rounds (no file changes, or identical findings)
- one cheap JSON-repair turn before failing a handoff

Inspect cost by role and team after a run:

```bash
helm stats <run-id>
```

Then, from inside that repository:

```bash
helm implement "Fix the failing test"
```

If you already have a plan document, give it to the main agent so it splits the
plan across sub-teams:

```bash
helm implement "Implement the attached plan" --plan plan.md
```

Helm creates a root integration worktree and branch `helm/<run-id>`, starts a
private `opencode serve` instance for the run, and asks the main agent to plan
the work. By default the main agent creates **one** sub-team; it splits into
multiple sub-teams only when the task is genuinely too big for a single team. Top-level sub-teams run in their own worktree and branch
`helm-team/<run-id>/<team-id>` under `run_dir/teams/`, scheduled in dependency
waves: independent teams run in parallel, approved teams are merged into the
parent, and teams that declare `depends_on` sibling ids start afterward from
the updated merged commit. Each sub-team's planner can optionally delegate
further dependency-aware parallel sub-sub-teams, up to `limits.max_depth`.

## Functional smoke-test comparison

These Task 1 / Task 2 runs are **functional smoke tests** to verify Helm works end-to-end, not formal benchmarks. Proper benchmarks against a standard/reference implementation will come later.

Smoke-test task: add an event-driven Notification & Audit Logging system
(`events`, `audit`, `notifications`, app integration, tests) to a small
dependency-free Node.js `users`/`orders` REST API. Task 2 is an incremental
follow-up on the same Task 1 branch: add a retrying `WebhookChannel` (max 3
attempts) and emit `notification.failed` into the audit log when retries fail.

- **Single strong agent:** one `opencode run` session on
  `deepseek/deepseek-v4-pro`.
- **Helm (default):** the default configuration uses
  `deepseek/deepseek-flash` for main, planner, implementer, reviewer, and triage
  unless the user changes a role's model; escalation to
  `deepseek/deepseek-v4-pro` happens only after failed rounds, and
  `fast_path = true` is on by default (single-team runs skip the planner and let
  the implementer plan inline; reviewer runs only when checks fail or the diff
  exceeds 5 files / 250 changed lines).

| Metric | Task 1 — Single strong | Task 1 — Helm (default) | Task 2 — Single strong | Task 2 — Helm (default) |
|---|---:|---:|---:|---:|
| Total cost | $0.07854 | **$0.02326** | $0.04823 | **$0.01820** |
| Wall-clock time | 168.3s | **93.0s** | 94.4s | **78.8s** |
| Tests | 20/20 pass | 17/17 pass | 25/25 pass | 21/21 pass |
| Files changed | 19 files, +612/−7 | 18 files, +756/−6 | 7 files, +210/−4 | 6 files, +303/−10 |
| Planner calls | n/a | 0 (skipped) | n/a | 0 (skipped) |
| Reviewer calls | n/a | 1 | n/a | 1 |
| README updated | yes | yes | yes | yes |
| Outcome | approved | approved | approved | approved |

Both Helm runs used the default configuration and fast path: the planner was
skipped, and the reviewer still ran because each diff exceeded the fast-path
size thresholds. Helm (default) cut Task 1 cost by **70%** and wall time by
**45%**, and Task 2 cost by **62%** and wall time by **17%** versus the single
strong agent.

## Run state

Run state is stored outside the repository under `~/.helm`:

```
~/.helm/runs/<run-id>/
  run.json          # task, plan, sessions, team tree, commits, handoffs, checks, usage, outcome
  opencode.json     # generated agent config for this run
  worktree/         # root integration git worktree
  teams/<id>/worktree/  # per-sub-team git worktree (preserved when frozen)
  logs/
    opencode.log
    team-<id>/checks-round-<n>.log
```

`run.json` is rewritten atomically after every step. The CLI exits `0` when all
sub-teams are approved and merged, and `1` when a sub-team freezes or the run
fails. A frozen sub-team's report is stored in `run.json` under
`freeze_reports`, and the main agent's response is stored under `main_report`.
