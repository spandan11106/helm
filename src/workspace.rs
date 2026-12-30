//! Git worktree-backed workspace for a single helm run.
//!
//! Each [`Workspace`] owns a dedicated git worktree on a `helm/<run_id>` branch
//! created from the target repo's HEAD, and exposes commit, check-log and diff
//! helpers used across rounds.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Cap (in bytes) on the check output returned to callers. The full combined
/// output is always persisted to the round's log file.
const MAX_OUTPUT_BYTES: usize = 16_000;
const TRUNCATION_MARKER: &str = "…[output truncated]…\n";

/// A per-run git worktree together with its base commit and branch.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// Resolved repo root; kept for callers that need it.
    #[allow(dead_code)]
    pub repo: PathBuf,
    pub worktree: PathBuf,
    pub base_commit: String,
    pub branch: String,
}

/// Outcome of running one round's check commands.
#[derive(Debug, Clone)]
pub struct CheckResult {
    pub passed: bool,
    pub output: String,
}

/// Size of the committed diff relative to this workspace's base commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffStats {
    pub files: usize,
    pub changed_lines: usize,
}

/// Run `git -C <dir> <args…>` and return its raw stdout, failing with the
/// command's combined stdout/stderr in the error when git exits non-zero.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("failed to spawn `git {}`", args.join(" ")))?;
    if !output.status.success() {
        anyhow::bail!(
            "`git {}` failed ({})\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stdout).trim_end(),
            String::from_utf8_lossy(&output.stderr).trim_end(),
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Keep only the tail of `text` so it fits in [`MAX_OUTPUT_BYTES`], snapping to
/// a char boundary so the result stays valid UTF-8.
fn truncate_tail(text: &str) -> String {
    let bytes = text.as_bytes();
    if bytes.len() <= MAX_OUTPUT_BYTES {
        return text.to_string();
    }
    let mut start = bytes.len() - MAX_OUTPUT_BYTES;
    while start < bytes.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    let mut out = String::with_capacity(TRUNCATION_MARKER.len() + bytes.len() - start);
    out.push_str(TRUNCATION_MARKER);
    out.push_str(&text[start..]);
    out
}

impl Workspace {
    /// Create the `helm/<run_id>` branch and a worktree for it under `run_dir`.
    ///
    /// Resolves the repo root via `git rev-parse --show-toplevel`, records the
    /// current HEAD as the base commit, and stores absolute paths throughout.
    pub fn create(repo: &Path, run_id: &str, run_dir: &Path) -> Result<Self> {
        let repo = repo
            .canonicalize()
            .with_context(|| format!("repo path {} does not exist", repo.display()))?;
        let base_commit = git(&repo, &["rev-parse", "HEAD"])
            .context("failed to resolve base commit")?
            .trim()
            .to_string();
        let branch = format!("helm/{run_id}");

        std::fs::create_dir_all(run_dir)
            .with_context(|| format!("failed to create run dir {}", run_dir.display()))?;
        let run_dir = run_dir
            .canonicalize()
            .with_context(|| format!("failed to resolve run dir {}", run_dir.display()))?;

        Self::create_from(&repo, &run_dir.join("worktree"), &branch, &base_commit)
    }

    /// Create a workspace at an explicit worktree path, branch, and base commit.
    ///
    /// - Canonicalizes `repo` (treated as a path inside the target repo) and resolves the
    ///   git root via `git -C <repo> rev-parse --show-toplevel`.
    /// - `base_commit` may be any git rev-ish (callers pass a full HEAD hash from the
    ///   parent worktree).
    /// - `worktree` and `branch` are caller-chosen; parent directories for `worktree`
    ///   are created first, and the stored path is made absolute/canonical.
    /// - Runs `git -C <root> worktree add -b <branch> <worktree> <base_commit>`.
    pub fn create_from(
        repo: &Path,
        worktree: &Path,
        branch: &str,
        base_commit: &str,
    ) -> Result<Self> {
        let repo = repo
            .canonicalize()
            .with_context(|| format!("repo path {} does not exist", repo.display()))?;
        let root = PathBuf::from(
            git(&repo, &["rev-parse", "--show-toplevel"])
                .context("failed to resolve repository root")?
                .trim(),
        );

        // Create the worktree's parent directories (if any), then resolve them so
        // the stored worktree path is absolute even for relative inputs.
        let parent = worktree.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(parent) = parent {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create worktree parent dir {}", parent.display())
            })?;
        }
        let name = worktree
            .file_name()
            .with_context(|| format!("worktree path {} has no file name", worktree.display()))?;
        let base_dir = match parent {
            Some(parent) => parent
                .canonicalize()
                .with_context(|| format!("failed to resolve worktree dir {}", parent.display()))?,
            None => std::env::current_dir().context("failed to resolve current directory")?,
        };
        let worktree = base_dir.join(name);

        // Paths are passed as separate args, so spaces are handled safely.
        let worktree_arg = worktree
            .to_str()
            .with_context(|| format!("worktree path {} is not valid UTF-8", worktree.display()))?;
        git(
            &root,
            &["worktree", "add", "-b", branch, worktree_arg, base_commit],
        )
        .context("failed to create git worktree")?;

        // Prefer the canonical path now that the worktree exists (best effort).
        let canonical = worktree.canonicalize();
        let worktree = canonical.unwrap_or(worktree);

        Ok(Self {
            repo: root,
            worktree,
            base_commit: base_commit.to_string(),
            branch: branch.to_string(),
        })
    }

    pub fn base_commit(&self) -> &str {
        &self.base_commit
    }

    pub fn worktree(&self) -> &Path {
        &self.worktree
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// Stage everything and commit it with a fallback identity, unless nothing
    /// changed — then the current HEAD is returned without a new commit.
    /// Returns the full HEAD hash after the operation.
    pub fn commit(&self, round: u32) -> Result<String> {
        git(&self.worktree, &["add", "-A"]).context("failed to stage changes")?;
        // `git diff --cached --quiet` exits 1 when anything is staged, 0 when not.
        let staged = std::process::Command::new("git")
            .arg("-C")
            .arg(&self.worktree)
            .args(["diff", "--cached", "--quiet"])
            .status()
            .context("failed to inspect staged changes")?;
        match staged.code() {
            Some(0) => return self.head(), // nothing staged: no commit
            Some(1) => {}
            other => anyhow::bail!("unexpected status while checking staged changes: {other:?}"),
        }
        let message = format!("helm: round {round}");
        git(
            &self.worktree,
            &[
                "-c",
                "user.name=helm",
                "-c",
                "user.email=helm@localhost",
                "commit",
                "-m",
                &message,
            ],
        )
        .context("failed to create commit")?;
        self.head()
    }

    /// Run `commands` sequentially in the worktree via `sh -c`, stopping at the
    /// first failing command. The full combined output (with a header and exit
    /// status per command) is written to `log_dir/checks-round-<round>.log`;
    /// the returned [`CheckResult`] carries a tail-truncated copy.
    pub async fn run_checks(
        &self,
        commands: &[String],
        round: u32,
        log_dir: &Path,
    ) -> Result<CheckResult> {
        tokio::fs::create_dir_all(log_dir)
            .await
            .with_context(|| format!("failed to create log dir {}", log_dir.display()))?;

        let mut log = String::new();
        let mut passed = true;

        for command in commands {
            log.push_str(&format!("$ {command}\n"));
            // Capture stdout+stderr together; merged after the fact (stdout
            // first) since the two streams cannot be interleaved exactly.
            let (body, status, ok) = match tokio::process::Command::new("sh")
                .arg("-c")
                .arg(command)
                .current_dir(&self.worktree)
                .output()
                .await
            {
                Ok(out) => {
                    let mut body = String::from_utf8_lossy(&out.stdout).into_owned();
                    body.push_str(&String::from_utf8_lossy(&out.stderr));
                    (body, format!("[{}]", out.status), out.status.success())
                }
                Err(err) => (
                    format!("failed to run command: {err}\n"),
                    "[spawn error]".to_string(),
                    false,
                ),
            };
            log.push_str(&body);
            if !body.is_empty() && !body.ends_with('\n') {
                log.push('\n');
            }
            log.push_str(&status);
            log.push_str("\n\n");
            if !ok {
                passed = false;
                break; // stop at the first failing command
            }
        }

        let log_path = log_dir.join(format!("checks-round-{round}.log"));
        tokio::fs::write(&log_path, log.as_bytes())
            .await
            .with_context(|| format!("failed to write check log {}", log_path.display()))?;

        Ok(CheckResult {
            passed,
            output: truncate_tail(&log),
        })
    }

    /// `git diff --no-color <base>..HEAD`: committed changes only.
    pub fn diff_from_base(&self) -> Result<String> {
        let range = format!("{}..HEAD", self.base_commit);
        git(&self.worktree, &["diff", "--no-color", &range])
            .with_context(|| format!("failed to diff from base {}", self.base_commit))
    }

    /// Summarize files changed and added+deleted lines from base to HEAD.
    pub fn diff_stats(&self) -> Result<DiffStats> {
        let range = format!("{}..HEAD", self.base_commit);
        let out = git(&self.worktree, &["diff", "--numstat", &range])
            .with_context(|| format!("failed to compute diff stats for {range}"))?;
        let mut stats = DiffStats {
            files: 0,
            changed_lines: 0,
        };
        for line in out.lines() {
            let mut parts = line.split('\t');
            let (Some(added), Some(deleted), Some(_path)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            stats.files += 1;
            stats.changed_lines +=
                added.parse::<usize>().unwrap_or(0) + deleted.parse::<usize>().unwrap_or(0);
        }
        Ok(stats)
    }

    /// `git diff --no-color <from>..<to>` for incremental reviews.
    pub fn diff_range(&self, from: &str, to: &str) -> Result<String> {
        let range = format!("{from}..{to}");
        git(&self.worktree, &["diff", "--no-color", &range])
            .with_context(|| format!("failed to diff range {range}"))
    }

    /// Merge `branch` into this workspace's currently checked-out branch with a
    /// `--no-ff` merge commit authored as `helm`.
    ///
    /// On failure (e.g. a conflict) the merge is aborted so the workspace is
    /// left clean, and the original git error — which carries the merge's
    /// stdout/stderr — is returned so callers can report the reason.
    pub fn merge_branch(&self, branch: &str, message: &str) -> Result<()> {
        let merge = git(
            &self.worktree,
            &[
                "-c",
                "user.name=helm",
                "-c",
                "user.email=helm@localhost",
                "merge",
                "--no-ff",
                "--no-edit",
                "-m",
                message,
                branch,
            ],
        );
        if merge.is_err() {
            // Best-effort cleanup; ignore abort errors (e.g. no merge in progress).
            let _ = git(&self.worktree, &["merge", "--abort"]);
        }
        merge.map(|_| ())
    }

    /// Full hash of this workspace's current HEAD.
    pub fn head(&self) -> Result<String> {
        git(&self.worktree, &["rev-parse", "HEAD"])
            .map(|hash| hash.trim().to_string())
            .context("failed to resolve HEAD")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// Initialize `dir` as a repo with one committed file. Identity and
    /// gpg-signing are configured locally so tests never touch global config.
    fn init_repo(dir: &Path) -> Result<()> {
        git(dir, &["init", "-q"])?;
        git(dir, &["config", "user.name", "helm-test"])?;
        git(dir, &["config", "user.email", "helm-test@localhost"])?;
        git(dir, &["config", "commit.gpgsign", "false"])?;
        fs::write(dir.join("file.txt"), "one\n")?;
        git(dir, &["add", "."])?;
        git(dir, &["commit", "-q", "-m", "init"])?;
        Ok(())
    }

    fn head_of(dir: &Path) -> String {
        git(dir, &["rev-parse", "HEAD"]).unwrap().trim().to_string()
    }

    fn count_commits(dir: &Path) -> usize {
        git(dir, &["rev-list", "--count", "HEAD"])
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// Temp dir with a fresh repo and a `Workspace` whose run dir deliberately
    /// contains a space to exercise path handling.
    fn setup() -> Result<(tempfile::TempDir, PathBuf, Workspace)> {
        let tmp = tempdir()?;
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo)?;
        init_repo(&repo)?;
        let run_dir = tmp.path().join("run dir");
        fs::create_dir_all(&run_dir)?;
        let ws = Workspace::create(&repo, "test-run", &run_dir)?;
        Ok((tmp, repo, ws))
    }

    #[test]
    fn create_makes_worktree_on_branch() -> Result<()> {
        let (_tmp, repo, ws) = setup()?;
        assert_eq!(ws.branch(), "helm/test-run");
        assert!(ws.worktree().is_absolute());
        assert!(ws.worktree().is_dir());
        assert_eq!(
            ws.worktree().file_name().and_then(|n| n.to_str()),
            Some("worktree")
        );
        assert!(ws.worktree().to_string_lossy().contains("run dir"));
        assert_eq!(ws.base_commit(), head_of(&repo));
        assert_eq!(head_of(ws.worktree()), ws.base_commit());
        let current = git(ws.worktree(), &["rev-parse", "--abbrev-ref", "HEAD"])?
            .trim()
            .to_string();
        assert_eq!(current, ws.branch());
        Ok(())
    }

    #[test]
    fn commit_records_changes_and_diff_shows_them() -> Result<()> {
        let (_tmp, _repo, ws) = setup()?;
        fs::write(ws.worktree().join("file.txt"), "two\n")?;
        let hash = ws.commit(1)?;
        assert_ne!(hash, ws.base_commit());
        assert_eq!(hash, head_of(ws.worktree()));
        let diff = ws.diff_from_base()?;
        assert!(
            diff.contains("-one"),
            "diff should remove old line:\n{diff}"
        );
        assert!(diff.contains("+two"), "diff should add new line:\n{diff}");
        Ok(())
    }

    #[test]
    fn diff_range_shows_only_changes_between_commits() -> Result<()> {
        let (_tmp, _repo, ws) = setup()?;
        fs::write(ws.worktree().join("a.txt"), "a\n")?;
        let first = ws.commit(1)?;
        fs::write(ws.worktree().join("b.txt"), "b\n")?;
        let second = ws.commit(2)?;
        let diff = ws.diff_range(&first, &second)?;
        assert!(diff.contains("b.txt"), "{diff}");
        assert!(!diff.contains("a.txt"), "{diff}");
        let stats = ws.diff_stats()?;
        assert_eq!(stats.files, 2);
        assert_eq!(stats.changed_lines, 2);
        Ok(())
    }

    #[test]
    fn commit_without_changes_keeps_head() -> Result<()> {
        let (_tmp, _repo, ws) = setup()?;
        // First make a real commit, then a no-op one.
        fs::write(ws.worktree().join("file.txt"), "two\n")?;
        let first = ws.commit(1)?;
        let count = count_commits(ws.worktree());
        let second = ws.commit(2)?;
        assert_eq!(second, first);
        assert_eq!(count_commits(ws.worktree()), count);
        Ok(())
    }

    #[test]
    fn commit_from_base_without_changes_is_noop() -> Result<()> {
        let (_tmp, _repo, ws) = setup()?;
        let count = count_commits(ws.worktree());
        let hash = ws.commit(1)?;
        assert_eq!(hash, ws.base_commit());
        assert_eq!(count_commits(ws.worktree()), count);
        Ok(())
    }

    #[tokio::test]
    async fn run_checks_passes_and_writes_log() -> Result<()> {
        let (tmp, _repo, ws) = setup()?;
        let log_dir = tmp.path().join("logs");
        let res = ws.run_checks(&["true".to_string()], 0, &log_dir).await?;
        assert!(res.passed);
        assert!(res.output.contains("true"));
        assert!(res.output.contains("exit status: 0"));
        assert!(log_dir.join("checks-round-0.log").is_file());
        Ok(())
    }

    #[tokio::test]
    async fn run_checks_stops_at_first_failure() -> Result<()> {
        let (tmp, _repo, ws) = setup()?;
        let log_dir = tmp.path().join("logs");
        let commands: Vec<String> = ["echo hello", "false", "echo never"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let res = ws.run_checks(&commands, 1, &log_dir).await?;
        assert!(!res.passed);
        assert!(res.output.contains("hello"), "output: {}", res.output);
        assert!(res.output.contains("false"), "output: {}", res.output);
        assert!(res.output.contains("exit status: 1"));
        assert!(!res.output.contains("never"), "output: {}", res.output);
        let log = fs::read_to_string(log_dir.join("checks-round-1.log"))?;
        assert!(log.contains("hello"));
        assert!(!log.contains("never"));
        Ok(())
    }

    #[tokio::test]
    async fn run_checks_truncates_long_output() -> Result<()> {
        let (tmp, _repo, ws) = setup()?;
        let log_dir = tmp.path().join("logs");
        let res = ws
            .run_checks(&["seq 1 8000".to_string()], 2, &log_dir)
            .await?;
        assert!(res.passed);
        assert!(res.output.starts_with(TRUNCATION_MARKER));
        assert!(res.output.len() < 17_000);
        // The full output is preserved in the log file.
        let log = fs::read(log_dir.join("checks-round-2.log"))?;
        assert!(log.len() > 16_000);
        Ok(())
    }

    /// Fresh repo + parent workspace fixture for merge tests.
    fn setup_parent(tmp: &Path) -> Result<Workspace> {
        let repo = tmp.join("repo");
        fs::create_dir_all(&repo)?;
        init_repo(&repo)?;
        Workspace::create(&repo, "parent", &tmp.join("parent run"))
    }

    #[test]
    fn create_from_uses_given_branch_and_worktree() -> Result<()> {
        let tmp = tempdir()?;
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo)?;
        init_repo(&repo)?;
        let base = head_of(&repo);

        // Parent dirs don't exist yet; create_from must create them.
        let worktree = tmp.path().join("nested").join("dir").join("child wt");
        let ws = Workspace::create_from(&repo, &worktree, "helm/test/1", &base)?;

        assert_eq!(ws.branch(), "helm/test/1");
        assert_eq!(ws.base_commit(), base);
        assert!(ws.worktree().is_absolute());
        assert!(ws.worktree().is_dir());
        assert_eq!(ws.worktree(), &fs::canonicalize(&worktree)?);
        let current = git(ws.worktree(), &["rev-parse", "--abbrev-ref", "HEAD"])?
            .trim()
            .to_string();
        assert_eq!(current, "helm/test/1");
        assert_eq!(head_of(ws.worktree()), base);

        fs::write(ws.worktree().join("new.txt"), "hi\n")?;
        let hash = ws.commit(1)?;
        assert_ne!(hash, base);
        assert_eq!(hash, ws.head()?);
        assert_eq!(hash.len(), 40, "head() should return a full hash");
        assert_eq!(hash, head_of(ws.worktree()));
        Ok(())
    }

    #[test]
    fn merge_branch_merges_child_into_parent() -> Result<()> {
        let tmp = tempdir()?;
        let parent = setup_parent(tmp.path())?;

        // Parent modifies file A and commits.
        fs::write(parent.worktree().join("file.txt"), "parent change\n")?;
        let parent_head = parent.commit(1)?;
        assert_ne!(parent_head, parent.base_commit());

        // Child branches from the parent's HEAD and adds file B.
        let child = Workspace::create_from(
            &parent.repo,
            &tmp.path().join("children").join("child 1"),
            "helm/test/1",
            &parent.head()?,
        )?;
        fs::write(child.worktree().join("b.txt"), "child\n")?;
        let child_head = child.commit(1)?;
        assert_ne!(child_head, parent_head);

        parent.merge_branch(child.branch(), "helm: merge child")?;

        assert!(
            parent.worktree().join("b.txt").is_file(),
            "file B should exist in the parent worktree after the merge"
        );
        assert_ne!(
            parent.head()?,
            parent_head,
            "parent HEAD should advance past its pre-merge commit"
        );
        // The parent's own edit survives the clean merge.
        assert_eq!(
            fs::read_to_string(parent.worktree().join("file.txt"))?,
            "parent change\n"
        );
        Ok(())
    }

    #[test]
    fn merge_branch_conflict_aborts_and_preserves_parent() -> Result<()> {
        let tmp = tempdir()?;
        let parent = setup_parent(tmp.path())?;
        // Child branches from the same base as the parent.
        let child = Workspace::create_from(
            &parent.repo,
            &tmp.path().join("child wt"),
            "helm/test/1",
            parent.base_commit(),
        )?;

        // Both sides edit the same file from the same base.
        fs::write(parent.worktree().join("file.txt"), "parent side\n")?;
        let parent_head = parent.commit(1)?;
        fs::write(child.worktree().join("file.txt"), "child side\n")?;
        child.commit(1)?;

        let err = parent
            .merge_branch(child.branch(), "helm: merge child")
            .expect_err("conflicting merge should fail");
        let msg = format!("{err:#}");
        assert!(
            msg.to_lowercase().contains("conflict"),
            "error should mention the conflict: {msg}"
        );

        // The aborted merge leaves the parent untouched.
        assert_eq!(
            fs::read_to_string(parent.worktree().join("file.txt"))?,
            "parent side\n"
        );
        assert_eq!(parent.head()?, parent_head, "HEAD must not move on abort");
        Ok(())
    }
}
