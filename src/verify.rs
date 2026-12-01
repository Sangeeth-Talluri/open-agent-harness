//! Verification, built to the harness-engineering standard:
//!
//! - **Honest checks.** Every check must report how many items it
//!   checked (the count is parsed from its output: `checked: N`, or
//!   common test-runner formats). A check that exits 0 but checked
//!   zero items is a *vacuous pass* and is reported as a failure —
//!   the exact failure mode behind checks that "stayed green forever"
//!   in real factories.
//! - **Canary self-test.** Before trusting the pipeline, `verify`
//!   runs two synthetic checks that must be reported as failures (a
//!   failing command, and a passing command that checked nothing).
//!   If the machinery calls either of them a pass, verification
//!   itself is broken and the run fails.
//! - **Revert test.** Run the checks on the current tree (they must
//!   pass), revert the change under test (uncommitted changes via
//!   `git stash`, or the last commit via a detached worktree), and
//!   run the checks again: at least one must fail. Checks that pass
//!   without the change are not evidence for the change.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckDef {
    pub name: String,
    pub command: String,
    /// Minimum items the check must report as checked (default 1).
    #[serde(default = "default_min_checked")]
    pub min_checked: usize,
    /// Optional command that must FAIL this check's machinery
    /// (a deliberate-fault canary for this specific check).
    #[serde(default)]
    pub expect_fail_command: Option<String>,
}

fn default_min_checked() -> usize {
    1
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub name: String,
    pub passed: bool,
    pub checked: usize,
    pub exit_code: i32,
    pub reason: String,
    pub output_tail: String,
}

/// Parse the checked-count from a check's output. Recognised formats
/// (last match in the output wins):
/// `checked: N`, `OAH_CHECKED=N`, `running N tests`, `N passed`,
/// `N examples`.
pub fn parse_checked_count(output: &str) -> Option<usize> {
    let mut found: Option<usize> = None;
    let lower = output.to_ascii_lowercase();
    for (i, _) in lower.match_indices("checked:") {
        let rest = &lower[i + "checked:".len()..];
        if let Some(n) = leading_number(rest) {
            found = Some(n);
        }
    }
    for (i, _) in lower.match_indices("oah_checked=") {
        let rest = &lower[i + "oah_checked=".len()..];
        if let Some(n) = leading_number(rest) {
            found = Some(n);
        }
    }
    for line in lower.lines() {
        let words: Vec<String> = line
            .split_whitespace()
            .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string())
            .collect();
        for w in 0..words.len() {
            if words[w] == "running" && w + 2 < words.len() && words[w + 2].starts_with("test") {
                if let Ok(n) = words[w + 1].parse::<usize>() {
                    found = Some(n);
                }
            }
            if (words[w] == "passed" || words[w] == "examples") && w >= 1 {
                if let Ok(n) = words[w - 1].parse::<usize>() {
                    found = Some(n);
                }
            }
        }
    }
    found
}

fn leading_number(s: &str) -> Option<usize> {
    let digits: String = s
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

pub fn run_one_check(def: &CheckDef, cwd: &Path) -> CheckResult {
    let output = std::process::Command::new("bash")
        .args(["-c", &def.command])
        .current_dir(cwd)
        .output();
    match output {
        Ok(out) => {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let exit_code = out.status.code().unwrap_or(-1);
            let checked = parse_checked_count(&text).unwrap_or(0);
            let tail: Vec<&str> = text.lines().rev().take(5).collect();
            let output_tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
            if exit_code != 0 {
                CheckResult {
                    name: def.name.clone(),
                    passed: false,
                    checked,
                    exit_code,
                    reason: format!("check exited with code {exit_code}"),
                    output_tail,
                }
            } else if checked < def.min_checked {
                CheckResult {
                    name: def.name.clone(),
                    passed: false,
                    checked,
                    exit_code,
                    reason: format!(
                        "vacuous pass: check exited 0 but only {checked} item(s) checked (minimum {}). A check that checks nothing is not evidence.",
                        def.min_checked
                    ),
                    output_tail,
                }
            } else {
                CheckResult {
                    name: def.name.clone(),
                    passed: true,
                    checked,
                    exit_code,
                    reason: format!("{checked} item(s) checked"),
                    output_tail,
                }
            }
        }
        Err(e) => CheckResult {
            name: def.name.clone(),
            passed: false,
            checked: 0,
            exit_code: -1,
            reason: format!("failed to run check: {e}"),
            output_tail: String::new(),
        },
    }
}

pub fn run_checks(defs: &[CheckDef], cwd: &Path) -> Vec<CheckResult> {
    defs.iter().map(|d| run_one_check(d, cwd)).collect()
}

/// The canary self-test: the machinery must call both of these
/// failures. Returns Ok(()) when the machinery is trustworthy.
pub fn canary_self_test(cwd: &Path) -> Result<()> {
    let failing = CheckDef {
        name: "canary-failing-command".to_string(),
        command: "echo 'checked: 3'; exit 1".to_string(),
        min_checked: 1,
        expect_fail_command: None,
    };
    let r1 = run_one_check(&failing, cwd);
    if r1.passed {
        return Err(anyhow!(
            "canary failed: a check with exit code 1 was reported as passing — the verification machinery is broken"
        ));
    }
    let vacuous = CheckDef {
        name: "canary-vacuous-pass".to_string(),
        command: "true".to_string(),
        min_checked: 1,
        expect_fail_command: None,
    };
    let r2 = run_one_check(&vacuous, cwd);
    if r2.passed {
        return Err(anyhow!(
            "canary failed: a check that checked nothing was reported as passing — the verification machinery is broken"
        ));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct VerifyReport {
    pub canary_ok: bool,
    pub results: Vec<CheckResult>,
    pub passed: bool,
}

/// Full verification: canary self-test + all checks + per-check
/// deliberate-fault canaries.
pub fn verify(defs: &[CheckDef], cwd: &Path) -> Result<VerifyReport> {
    canary_self_test(cwd)?;
    let mut results = run_checks(defs, cwd);
    for def in defs {
        if let Some(cmd) = &def.expect_fail_command {
            let canary_def = CheckDef {
                name: format!("{} (deliberate-fault canary)", def.name),
                command: cmd.clone(),
                min_checked: def.min_checked,
                expect_fail_command: None,
            };
            let mut r = run_one_check(&canary_def, cwd);
            if r.passed {
                r.passed = false;
                r.reason = "deliberate-fault canary PASSED — this check cannot detect the fault it exists to catch".to_string();
                results.push(r);
            } else {
                results.push(CheckResult {
                    name: canary_def.name,
                    passed: true,
                    checked: r.checked,
                    exit_code: r.exit_code,
                    reason: "deliberate fault correctly detected as a failure".to_string(),
                    output_tail: r.output_tail,
                });
            }
        }
    }
    let passed = results.iter().all(|r| r.passed);
    Ok(VerifyReport {
        canary_ok: true,
        results,
        passed,
    })
}

#[derive(Debug, Serialize)]
pub struct RevertReport {
    pub baseline_passed: bool,
    pub reverted_any_failed: bool,
    pub method: String,
    pub restored: bool,
    pub passed: bool,
    pub baseline: Vec<CheckResult>,
    pub reverted: Vec<CheckResult>,
    pub notes: Vec<String>,
}

fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        return Err(anyhow!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The revert test. See the module docs for the method.
pub fn revert_test(defs: &[CheckDef], cwd: &Path) -> Result<RevertReport> {
    let mut notes = Vec::new();
    let baseline = run_checks(defs, cwd);
    let baseline_passed = baseline.iter().all(|r| r.passed);
    if !baseline_passed {
        return Ok(RevertReport {
            baseline_passed: false,
            reverted_any_failed: false,
            method: "none".to_string(),
            restored: true,
            passed: false,
            baseline,
            reverted: Vec::new(),
            notes: vec![
                "baseline checks do not pass on the current tree; the revert test is meaningless until they do".to_string(),
            ],
        });
    }
    let status = git(cwd, &["status", "--porcelain"])?;
    let (reverted, method, restored) = if !status.is_empty() {
        // Uncommitted changes: stash them (including untracked), run
        // checks on the clean tree, then restore.
        git(cwd, &["stash", "push", "--include-untracked", "-m", "oah-revert-test"])?;
        let results = run_checks(defs, cwd);
        let pop = git(cwd, &["stash", "pop"]);
        let restored = pop.is_ok();
        if !restored {
            notes.push("WARNING: `git stash pop` failed — the change is still in the stash. Run `git stash list` and restore it manually.".to_string());
        }
        (results, "git stash of uncommitted changes".to_string(), restored)
    } else {
        // Clean tree: run checks in a detached worktree at HEAD~1.
        let has_parent = git(cwd, &["rev-parse", "--verify", "HEAD~1"]).is_ok();
        if !has_parent {
            return Ok(RevertReport {
                baseline_passed: true,
                reverted_any_failed: false,
                method: "none".to_string(),
                restored: true,
                passed: false,
                baseline,
                reverted: Vec::new(),
                notes: vec![
                    "working tree is clean and there is no parent commit to revert to; nothing to revert-test".to_string(),
                ],
            });
        }
        let tmp = std::env::temp_dir().join(format!("oah-revert-{}", uuid::Uuid::new_v4()));
        let tmp_str = tmp.to_string_lossy().to_string();
        git(cwd, &["worktree", "add", "--detach", &tmp_str, "HEAD~1"])?;
        let results = run_checks(defs, &tmp);
        let removed = git(cwd, &["worktree", "remove", "--force", &tmp_str]).is_ok();
        if !removed {
            notes.push(format!(
                "WARNING: could not remove temporary worktree at {tmp_str}; remove it with `git worktree remove --force`"
            ));
        }
        (results, "detached worktree at HEAD~1".to_string(), removed)
    };
    let reverted_any_failed = reverted.iter().any(|r| !r.passed);
    let passed = baseline_passed && reverted_any_failed && restored;
    if !reverted_any_failed {
        notes.push(
            "all checks still pass without the change — the checks are not evidence for this change"
                .to_string(),
        );
    }
    Ok(RevertReport {
        baseline_passed,
        reverted_any_failed,
        method,
        restored,
        passed,
        baseline,
        reverted,
        notes,
    })
}

pub fn default_checks() -> Vec<CheckDef> {
    Vec::new()
}

pub fn checks_from_toml(value: &toml::Value) -> Vec<CheckDef> {
    let mut out = Vec::new();
    if let Some(arr) = value.get("checks").and_then(|c| c.as_array()) {
        for item in arr {
            if let Ok(def) = item.clone().try_into::<CheckDef>() {
                out.push(def);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_parsing() {
        assert_eq!(parse_checked_count("checked: 42 files"), Some(42));
        assert_eq!(parse_checked_count("running 17 tests\n"), Some(17));
        assert_eq!(parse_checked_count("test result: ok. 9 passed; 0 failed"), Some(9));
        assert_eq!(parse_checked_count("nothing here"), None);
        assert_eq!(parse_checked_count("OAH_CHECKED=7"), Some(7));
    }

    #[test]
    fn vacuous_pass_is_failure() {
        let def = CheckDef {
            name: "noop".into(),
            command: "true".into(),
            min_checked: 1,
            expect_fail_command: None,
        };
        let r = run_one_check(&def, Path::new("."));
        assert!(!r.passed);
        assert!(r.reason.contains("vacuous pass"));
    }

    #[test]
    fn real_check_passes_with_count() {
        let def = CheckDef {
            name: "count".into(),
            command: "echo 'checked: 5 items'".into(),
            min_checked: 1,
            expect_fail_command: None,
        };
        let r = run_one_check(&def, Path::new("."));
        assert!(r.passed, "{}", r.reason);
        assert_eq!(r.checked, 5);
    }

    #[test]
    fn canary_self_test_ok() {
        canary_self_test(Path::new(".")).unwrap();
    }

    #[test]
    fn revert_test_detects_unchecked_change() {
        // Build a temp git repo: commit a "broken" state, then make an
        // uncommitted change that fixes it. The check greps for the
        // fixed string and reports a count.
        let dir = std::env::temp_dir().join(format!("oah-verify-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap()
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(dir.join("code.txt"), "status: broken\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "broken"]);
        // The agent's uncommitted fix:
        std::fs::write(dir.join("code.txt"), "status: fixed\n").unwrap();
        let def = CheckDef {
            name: "fixed-marker".into(),
            command: "n=$(grep -c 'status: fixed' code.txt || true); echo \"checked: $n\"; test \"$n\" -ge 1".into(),
            min_checked: 1,
            expect_fail_command: None,
        };
        let report = revert_test(&[def], &dir).unwrap();
        assert!(report.baseline_passed, "{:?}", report.baseline);
        assert!(report.reverted_any_failed, "{:?}", report.reverted);
        assert!(report.restored);
        assert!(report.passed, "{:?}", report.notes);
        // The fix is back in place after the test.
        let after = std::fs::read_to_string(dir.join("code.txt")).unwrap();
        assert!(after.contains("fixed"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
