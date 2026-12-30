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
model = "deepseek/deepseek-v4-pro"

[roles.planner]
model = "deepseek/deepseek-v4-pro"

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

Models are any `provider/model` listed by `opencode models`. Each role also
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
helm run "Fix the failing test"
```

If you already have a plan document, give it to the main agent so it splits the
plan across sub-teams:

```bash
helm run "Implement the attached plan" --plan plan.md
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

## Benchmark

Benchmark task: add an event-driven Notification & Audit Logging system
(`events`, `audit`, `notifications`, app integration, tests) to a small
dependency-free Node.js `users`/`orders` REST API. Both setups started from the
same base commit and received the same prompt.

- **Single strong agent:** one `opencode run` session on
  `deepseek/deepseek-v4-pro`.
- **Single cheap agent:** one `opencode run` session on
  `deepseek/deepseek-flash`.
- **Helm (strong main):** main and escalation models on
  `deepseek/deepseek-v4-pro`; planner, implementer, reviewer, and triage on
  `deepseek/deepseek-flash`; `max_rounds = 4`, `max_depth = 2`, escalation
  after failed rounds.
- **Helm (cheap main):** same as above, but the main agent also uses
  `deepseek/deepseek-flash`.

### Final Task 1 result

| Metric | Single strong agent | Single cheap agent | Helm (strong main) | Helm (cheap main) |
|---|---:|---:|---:|---:|
| Total cost | $0.09699 | **$0.01306** | $0.05620 | $0.02862 |
| Wall-clock time | 204.7s | **50.9s** | 134.2s | 107.2s |
| High-tier model spend | 100% | 0% | 56.4% (main) | 0% |
| Tests | 18/18 pass | 18/18 pass | 23/23 pass | 22/22 pass |
| Outcome | approved | approved | approved | approved |
| Files changed | 19 files, +562/−6 | 21 files, +728/−5 | 18 files, +842/−6 | 18 files, +817/−7 |
| Docs | README updated | README updated | README unchanged | README updated |

Helm strong-main cost breakdown:

| Role | Cost | Share |
|---|---:|---:|
| main (`v4-pro`) | $0.0317 | 56.4% |
| planner (`flash`) | $0.0087 | 15.5% |
| implementer (`flash`) | $0.0098 | 17.4% |
| reviewer (`flash`) | $0.0060 | 10.7% |
| triage | $0.0000 | 0% |

### Iterations

| Run | Changes | Outcome | Cost | Time | Notes |
|---|---|---|---:|---:|---|
| 1 | First parallel teams, no dependency scheduling | Frozen | $0.28884 | 459.2s | Integration team ran in parallel with the module teams it depended on. It consumed **77.8%** of cost; one stuck round cost **53.4%** after escalation. The main agent's freeze report correctly diagnosed the dependency ordering bug. |
| 2 | Dependency-wave scheduling | Approved | $0.10909 | 242.1s | 5 teams; integration/test teams branched from merged upstream commits; 39 tests passed. |
| 3 | Default to one sub-team, failure-based escalation, cheap triage before main | Approved | **$0.05620** | **134.2s** | Main created 1 team; one cheap implement/review round; 23 tests passed. Triage path was not needed. |
| 4 | Same as run 3, but main agent also on Flash | Approved | **$0.02862** | **107.2s** | Main created 1 team; 22 tests passed; no model escalation used. Cost by role: main $0.0023, planner $0.0090, implementer $0.0111, reviewer $0.0062, triage $0. |
| 5 | Fast path + placement/quality reviewer gates | Approved | $0.11103 | 240.0s | Main kept full pipeline (`fast_path: false`, diff 22 files/1,015 lines). Placement followed `src/modules/`; README updated; reviewer found 1 issue in round 1 and approved round 2; 24 tests passed. |

Single-agent cheap baseline: one `opencode run` session on
`deepseek/deepseek-flash`, approved in 50.9s for **$0.01306** with 18/18 tests
passing and 21 files changed (+728/−5).

### Task 2 — incremental WebhookChannel + retry/audit

Task 2 was run on top of the Task 1 branch:

> Add a `WebhookChannel` to the `notifications` module with retry backoff (max 3
> attempts), and emit a `notification.failed` event into the audit log if all
> retries fail.

| Metric | Single cheap agent | Helm full pipeline | Helm fast path |
|---|---:|---:|---:|
| Total cost | **$0.00689** | $0.02170 | $0.01643 |
| Wall-clock time | **30.9s** | 77.5s | 59.7s |
| Planner calls | 0 | 1 | **0** |
| Reviewer calls | 0 | 1 | 1 (diff exceeded thresholds) |
| Tests | 20/20 pass | 33/33 pass | 28/28 pass |
| Diff | 7 files, +212/−7 | 7 files, +498/−3 | 7 files, +281/−9 |
| Outcome | approved | approved | approved |

The second Helm Task 2 run selected `fast_path: true`, skipped the planner, and
cut cost from $0.02170 to **$0.01643** and time from 77.5s to **59.7s**. The
reviewer still ran because the actual diff (7 files / 290 changed lines) exceeded
the fast-path thresholds (5 files / 250 lines).

The triage recovery path is implemented and covered indirectly but was not
exercised live in these runs.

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
