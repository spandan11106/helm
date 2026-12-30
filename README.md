# helm

Controlled multi-model coding loops, written in Rust.

Helm runs a coding task as a hierarchy of OpenCode sessions:

```
main agent -> splits task into sub-teams
  sub-team -> planner -> (optional sub-sub-teams, recursive)
           -> implementer -> checks -> reviewer -> approved / retry
```

Each role can use a different model. The implementer keeps one session across
rounds; each reviewer round gets a fresh session. Helm runs checks itself and
records the plans, handoffs, commits, tokens, and cost for every step.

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
max_usd = 2.0
max_depth = 2

[roles.main]
model = "deepseek/deepseek-v4-pro"

[roles.planner]
model = "deepseek/deepseek-v4-pro"

[roles.implementer]
model = "deepseek/deepseek-flash"

[roles.reviewer]
model = "deepseek/deepseek-v4-pro"

[checks]
commands = ["cargo build", "cargo test"]
```

Models are any `provider/model` listed by `opencode models`.

Then, from inside that repository:

```bash
helm run "Fix the failing test"
```

If you already have a plan document, give it to the main agent so it splits the
plan across sub-teams:

```bash
helm run "Implement the attached plan" --plan plan.md
```

Helm creates a git worktree and branch `helm/<run-id>`, starts a private
`opencode serve` instance for the run, and runs the main agent followed by each
sub-team. The main agent decides how many top-level sub-teams the task needs.
Each sub-team's planner can optionally delegate further sub-sub-teams, up to
`limits.max_depth`.

## Run state

Run state is stored outside the repository under `~/.helm`:

```
~/.helm/runs/<run-id>/
  run.json          # task, plan, sessions, teams, commits, handoffs, checks, usage, outcome
  opencode.json     # generated agent config for this run
  worktree/         # git worktree where the agents work
  logs/
    opencode.log
    team-<id>/checks-round-<n>.log
```

`run.json` is rewritten atomically after every step. The CLI exits `0` when all
sub-teams are approved and `1` when the run escalates or fails.
