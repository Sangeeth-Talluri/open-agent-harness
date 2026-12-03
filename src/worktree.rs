//! Git worktree isolation for team agents.
//!
//! When a team runs inside a git repository, each agent gets its
//! own worktree on its own branch (`oah-team/<agent-name>`),
//! created from the repository's current HEAD, and its file tools
//! and bash run rooted there — two agents can edit the same path
//! without colliding. The harness never merges and never pushes:
//! on completion it records the branch, the commits the agent
//! made, and a diff stat against the base, and merging stays a
//! normal (human-gated) git action for the user or lead.
//!
//! Worktrees are kept after the run for inspection and removed
//! explicitly (`oah agents --clean`); removal refuses a worktree
//! with uncommitted changes and reports them instead.
//!
//! Everything here is a thin, honest wrapper over the `git` CLI:
//! a failed command surfaces git's own stderr, never a guess.

use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// One agent's worktree: where it lives, its branch, and the
/// commit it was created from (the base for logs and diffs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: String,
    pub base_commit: String,
}

/// What a worktree holds relative to its base commit.
#[derive(Debug, Clone, Default)]
pub struct WorktreeStatus {
    /// `git log --oneline base..HEAD` subjects, newest first.
    pub commits: Vec<String>,
    /// The summary line of `git diff --stat base` ("" when the
    /// tree matches the base).
    pub diff_stat: String,
    /// Uncommitted changes (staged, unstaged, or untracked), as
    /// `git status --porcelain` lines.
    pub changes: Vec<String>,
}

impl WorktreeStatus {
    pub fn dirty(&self) -> bool {
        !self.changes.is_empty()
    }

    /// One-line summary for an agent's status / blackboard
    /// result: branch, commit count (with subjects), diff stat,
    /// and uncommitted changes when present.
    pub fn summary(&self, branch: &str) -> String {
        let mut s = format!("branch {branch} · {} commit(s)", self.commits.len());
        if !self.commits.is_empty() {
            s.push_str(&format!(": {}", self.commits.join("; ")));
        }
        if self.diff_stat.is_empty() {
            s.push_str(" · no file changes vs base");
        } else {
            s.push_str(&format!(" · diff vs base: {}", self.diff_stat));
        }
        if self.dirty() {
            s.push_str(&format!(
                " · {} uncommitted change(s)",
                self.changes.len()
            ));
        }
        s
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| anyhow!("running git: {e}"))?;
    if !out.status.success() {
        return Err(anyhow!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Whether a `git` binary is usable at all (tests skip without
/// it; the runtime treats a missing git as "not a repository").
pub fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The root of the repository containing `cwd`, or `None` when
/// `cwd` is not inside a git work tree (or git is unavailable).
pub fn repo_root(cwd: &Path) -> Option<PathBuf> {
    git(cwd, &["rev-parse", "--show-toplevel"])
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// The current HEAD commit of the repository at `repo`.
pub fn head_commit(repo: &Path) -> Option<String> {
    git(repo, &["rev-parse", "HEAD"])
        .ok()
        .filter(|s| !s.is_empty())
}

/// Whether `branch` exists in the repository.
fn branch_exists(repo: &Path, branch: &str) -> bool {
    git(repo, &["rev-parse", "--verify", &format!("refs/heads/{branch}")]).is_ok()
}

/// Whether `path` is already a registered worktree of `repo`.
fn is_registered_worktree(repo: &Path, path: &Path) -> bool {
    let Ok(list) = git(repo, &["worktree", "list", "--porcelain"]) else {
        return false;
    };
    let want = format!("worktree {}", path.display());
    list.lines().any(|l| l.trim() == want)
}

/// Create (or reuse) the worktree for `branch` at `path`, from
/// the repository's current HEAD. Reuse is deliberate: a resumed
/// session or a re-spawned agent name picks its worktree back up
/// instead of failing.
pub fn create(repo: &Path, path: &Path, branch: &str) -> Result<WorktreeInfo> {
    let base = head_commit(repo)
        .ok_or_else(|| anyhow!("repository at {} has no HEAD commit yet", repo.display()))?;
    if is_registered_worktree(repo, path) {
        return Ok(WorktreeInfo {
            path: path.to_path_buf(),
            branch: branch.to_string(),
            base_commit: base,
        });
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if branch_exists(repo, branch) {
        git(repo, &["worktree", "add", &path.display().to_string(), branch])?;
    } else {
        git(
            repo,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                &path.display().to_string(),
                "HEAD",
            ],
        )?;
    }
    Ok(WorktreeInfo {
        path: path.to_path_buf(),
        branch: branch.to_string(),
        base_commit: base,
    })
}

/// Commits, diff stat, and uncommitted changes of the worktree
/// at `path` relative to `base`.
pub fn status(path: &Path, base: &str) -> WorktreeStatus {
    let commits = git(path, &["log", "--oneline", &format!("{base}..HEAD")])
        .map(|s| {
            s.lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let diff_stat = git(path, &["diff", "--stat", base])
        .map(|s| {
            s.lines()
                .last()
                .map(|l| l.trim().to_string())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let changes = git(path, &["status", "--porcelain"])
        .map(|s| {
            s.lines()
                .map(|l| l.to_string())
                .filter(|l| !l.trim().is_empty())
                .collect()
        })
        .unwrap_or_default();
    WorktreeStatus {
        commits,
        diff_stat,
        changes,
    }
}

/// How many commits `branch` carries beyond `base`.
pub fn commits_ahead(repo: &Path, branch: &str, base: &str) -> usize {
    git(repo, &["rev-list", "--count", &format!("{base}..{branch}")])
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// Remove the worktree at `path` (git itself refuses a dirty
/// one; callers pre-check with `status` to report the changes).
pub fn remove(repo: &Path, path: &Path) -> Result<()> {
    git(repo, &["worktree", "remove", &path.display().to_string()])?;
    git(repo, &["worktree", "prune"])?;
    Ok(())
}

/// Delete a branch (used only when it carries no commits beyond
/// its base, so nothing is lost).
pub fn delete_branch(repo: &Path, branch: &str) -> Result<()> {
    git(repo, &["branch", "-D", branch])?;
    Ok(())
}

/// The main worktree's root for the repository that `path`
/// belongs to (the place `git worktree` commands should run
/// from), resolved via the common git dir.
pub fn main_root(path: &Path) -> Option<PathBuf> {
    let common = git(path, &["rev-parse", "--git-common-dir"]).ok()?;
    let common = if Path::new(&common).is_absolute() {
        PathBuf::from(common)
    } else {
        path.join(common)
    };
    // <root>/.git (or a bare common dir): the root is its parent.
    common.parent().map(|p| p.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("oah-wt-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Init a repo with one committed file; returns (dir, base).
    fn repo_with_file(tag: &str) -> (PathBuf, String) {
        let dir = temp_dir(tag);
        git_ok(&dir, &["init", "-q"]);
        std::fs::write(dir.join("shared.txt"), "base\n").unwrap();
        git_ok(&dir, &["add", "."]);
        git_ok(
            &dir,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "base",
            ],
        );
        let base = head_commit(&dir).unwrap();
        (dir, base)
    }

    #[test]
    fn non_repo_has_no_root() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("plain");
        assert!(repo_root(&dir).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn create_status_commit_remove_cycle() {
        if !git_available() {
            return;
        }
        let (repo, base) = repo_with_file("cycle");
        let wt = repo.join("wts").join("alice");
        let info = create(&repo, &wt, "oah-team/alice").unwrap();
        assert_eq!(info.branch, "oah-team/alice");
        assert_eq!(info.base_commit, base);
        assert_eq!(
            std::fs::read_to_string(wt.join("shared.txt")).unwrap(),
            "base\n"
        );
        // Uncommitted change: dirty, reported, no commits yet.
        std::fs::write(wt.join("shared.txt"), "alice\n").unwrap();
        let st = status(&wt, &base);
        assert!(st.dirty());
        assert!(st.commits.is_empty());
        assert!(st.summary("oah-team/alice").contains("uncommitted"));
        // Commit it: the branch now carries exactly that change,
        // and the main tree is untouched.
        git_ok(&wt, &["add", "."]);
        git_ok(
            &wt,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "alice change",
            ],
        );
        let st = status(&wt, &base);
        assert!(!st.dirty());
        assert_eq!(st.commits.len(), 1);
        assert!(st.commits[0].contains("alice change"));
        assert!(st.diff_stat.contains("1 file changed"));
        assert_eq!(commits_ahead(&repo, "oah-team/alice", &base), 1);
        assert_eq!(
            std::fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "base\n"
        );
        // Clean removal; the branch (with its commit) survives.
        remove(&repo, &wt).unwrap();
        assert!(!wt.exists());
        assert!(branch_exists(&repo, "oah-team/alice"));
        std::fs::remove_dir_all(&repo).ok();
    }

    #[test]
    fn two_worktrees_edit_the_same_path_without_colliding() {
        if !git_available() {
            return;
        }
        let (repo, base) = repo_with_file("two");
        let wa = repo.join("wts").join("alice");
        let wb = repo.join("wts").join("bob");
        create(&repo, &wa, "oah-team/alice").unwrap();
        create(&repo, &wb, "oah-team/bob").unwrap();
        std::fs::write(wa.join("shared.txt"), "alice\n").unwrap();
        std::fs::write(wb.join("shared.txt"), "bob\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(wa.join("shared.txt")).unwrap(),
            "alice\n"
        );
        assert_eq!(
            std::fs::read_to_string(wb.join("shared.txt")).unwrap(),
            "bob\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "base\n"
        );
        let _ = base;
        std::fs::remove_dir_all(&repo).ok();
    }
}
