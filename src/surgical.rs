//! The surgical gate: diff-scope enforcement against declared
//! ownership — the surgical-changes principle (every changed
//! line must trace directly to the user's request), mechanized.
//!
//! oah has always *declared* scope — BuildContract ownership,
//! swarm track `owned_files` — but declaration was not
//! enforcement. This module computes the partition of an actual
//! change set against the declaration:
//!
//! - **in-scope** — the file matches a declared ownership entry
//!   (exact path, directory prefix, or a `*` glob);
//! - **incidental** — a well-known generated/lock file changed
//!   alongside at least one in-scope change (listed, allowed);
//! - **out-of-scope** — everything else. The drive-by refactor,
//!   the unrelated formatting sweep, the file nobody claimed.
//!
//! The report is the default; `[verify] surgical = "fail"` turns
//! out-of-scope changes into a gate. Out-of-scope findings also
//! become lesson candidates (kind `scope_violation` in
//! `crate::lessons`): an agent that repeatedly edits outside its
//! declared scope earns a standard, not just a report.

use std::path::Path;

/// How the surgical report binds (from `[verify] surgical`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurgicalMode {
    /// Print the partition; never fail on it.
    ReportOnly,
    /// Out-of-scope changes fail the verify run.
    Fail,
}

/// The partition of one change set against declared ownership.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScopeReport {
    pub in_scope: Vec<String>,
    pub incidental: Vec<String>,
    pub out_of_scope: Vec<String>,
}

impl ScopeReport {
    pub fn is_clean(&self) -> bool {
        self.out_of_scope.is_empty()
    }

    /// One-line summary, e.g. for a phase report.
    pub fn summary(&self) -> String {
        format!(
            "in-scope {}, incidental {}, out-of-scope {}",
            self.in_scope.len(),
            self.incidental.len(),
            self.out_of_scope.len()
        )
    }
}

/// Generated / lock files whose change is a normal side effect
/// of an in-scope change (a dependency edit rewrites the lock).
const INCIDENTAL_BASENAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "go.sum",
    "Gemfile.lock",
    "poetry.lock",
    "composer.lock",
    "uv.lock",
];

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Does `path` match one declared ownership entry? Entries are
/// file paths, directory paths (a trailing `/` or a path that
/// prefixes at a `/` boundary), or simple globs where `*`
/// matches any run of characters including `/`.
pub fn owned_match(path: &str, owned: &str) -> bool {
    let owned = owned.trim().trim_start_matches("./");
    let path = path.trim().trim_start_matches("./");
    if owned.is_empty() {
        return false;
    }
    // Pattern matching is boundary code: an ownership entry past
    // the glob pattern limit, or a path past the glob path limit,
    // matches nothing — out of scope, never silently in scope —
    // so a crafted entry cannot make the write-scope check scan
    // or allocate without bound. Same limits as the tool glob
    // matcher (`crate::tools::glob_match`).
    if owned.len() > crate::tools::MAX_GLOB_PATTERN_BYTES
        || path.len() > crate::tools::MAX_GLOB_PATH_BYTES
    {
        return false;
    }
    if owned.contains('*') {
        return glob_match(owned, path);
    }
    if owned == path {
        return true;
    }
    // Directory ownership: "src/api" or "src/api/" owns
    // everything under it.
    let dir = owned.trim_end_matches('/');
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

/// Minimal glob: `*` matches any (possibly empty) run of
/// characters, including `/`. No other metacharacters.
fn glob_match(pattern: &str, text: &str) -> bool {
    // Classic two-pointer glob match with backtracking on '*'.
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Partition `changed` against the declared `owned` set.
pub fn partition(changed: &[String], owned: &[String]) -> ScopeReport {
    let mut report = ScopeReport::default();
    for file in changed {
        if owned.iter().any(|o| owned_match(file, o)) {
            report.in_scope.push(file.clone());
        } else {
            report.out_of_scope.push(file.clone());
        }
    }
    // Lock/generated files are incidental only when they ride
    // along with a real in-scope change; a lockfile changed
    // alone is out-of-scope like anything else.
    if !report.in_scope.is_empty() {
        let mut rest = Vec::new();
        for file in report.out_of_scope.drain(..) {
            if INCIDENTAL_BASENAMES.contains(&basename(&file)) {
                report.incidental.push(file);
            } else {
                rest.push(file);
            }
        }
        report.out_of_scope = rest;
    }
    report.in_scope.sort();
    report.incidental.sort();
    report.out_of_scope.sort();
    report
}

fn git_lines(cwd: &Path, args: &[&str]) -> Vec<String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| l.to_string())
            .collect(),
        _ => Vec::new(),
    }
}

/// The working tree's changed files (staged, unstaged, and
/// untracked), repo-relative. Empty outside a git repository —
/// the caller reports "no change set" rather than inventing one.
pub fn changed_files(cwd: &Path) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    // Porcelain covers staged + unstaged + untracked in one pass.
    for line in git_lines(cwd, &["status", "--porcelain"]) {
        if line.len() < 4 {
            continue;
        }
        let mut path = line[3..].trim().to_string();
        // Renames print "old -> new": the new path is the change.
        if let Some((_, new)) = path.split_once(" -> ") {
            path = new.trim().to_string();
        }
        let path = path.trim_matches('"').to_string();
        if !path.is_empty() && !files.contains(&path) {
            files.push(path);
        }
    }
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned() -> Vec<String> {
        vec![
            "src/verify.rs".to_string(),
            "src/api".to_string(),
            "docs/*.md".to_string(),
        ]
    }

    #[test]
    fn matching_rules_exact_dir_and_glob() {
        assert!(owned_match("src/verify.rs", "src/verify.rs"));
        assert!(owned_match("./src/verify.rs", "src/verify.rs"));
        assert!(owned_match("src/api/handlers.rs", "src/api"));
        assert!(owned_match("src/api/handlers.rs", "src/api/"));
        assert!(!owned_match("src/apis.rs", "src/api"), "prefix must end at a boundary");
        assert!(owned_match("docs/guide.md", "docs/*.md"));
        assert!(!owned_match("docs/guide.txt", "docs/*.md"));
        assert!(!owned_match("src/other.rs", "src/verify.rs"));
    }

    #[test]
    fn over_limit_ownership_matches_nothing() {
        // Fail closed: an entry past the pattern limit is out of
        // scope for everything, even a path it would have matched
        // unbounded; same for a path past the path limit.
        let over = format!("src/{}*", "a".repeat(crate::tools::MAX_GLOB_PATTERN_BYTES));
        assert!(!owned_match("src/anything.rs", &over));
        let long_path = format!("src/{}.rs", "a".repeat(crate::tools::MAX_GLOB_PATH_BYTES));
        assert!(!owned_match(&long_path, "src/*.rs"));
        assert!(owned_match("src/lib.rs", "src/*.rs"));
    }

    #[test]
    fn partition_sorts_files_into_the_three_buckets() {
        let changed = vec![
            "src/verify.rs".to_string(),       // in-scope (exact)
            "src/api/new.rs".to_string(),      // in-scope (dir)
            "Cargo.lock".to_string(),          // incidental (rides along)
            "src/unrelated.rs".to_string(),    // out-of-scope
            "README.md".to_string(),           // out-of-scope
        ];
        let report = partition(&changed, &owned());
        assert_eq!(report.in_scope, vec!["src/api/new.rs", "src/verify.rs"]);
        assert_eq!(report.incidental, vec!["Cargo.lock"]);
        assert_eq!(report.out_of_scope, vec!["README.md", "src/unrelated.rs"]);
        assert!(!report.is_clean());
        assert_eq!(
            report.summary(),
            "in-scope 2, incidental 1, out-of-scope 2"
        );
    }

    #[test]
    fn lockfile_alone_is_out_of_scope_not_incidental() {
        let changed = vec!["Cargo.lock".to_string()];
        let report = partition(&changed, &owned());
        assert!(report.incidental.is_empty());
        assert_eq!(report.out_of_scope, vec!["Cargo.lock"]);
    }

    #[test]
    fn changed_files_reads_a_real_repo() {
        let dir = std::env::temp_dir().join(format!("oah-surgical-{}", uuid::Uuid::new_v4()));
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
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "base"]);
        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        std::fs::write(dir.join("b.txt"), "new\n").unwrap();
        let files = changed_files(&dir);
        assert_eq!(files, vec!["a.txt".to_string(), "b.txt".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }
}
