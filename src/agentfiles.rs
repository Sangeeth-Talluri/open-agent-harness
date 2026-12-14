//! Audit of agent context files (`CLAUDE.md`, `AGENTS.md`, and
//! friends) — the always-loaded steering documents.
//!
//! These files bloat and go stale: every line is paid for in
//! context on every turn, yet rules accrete because adding one
//! feels safe and removing one feels risky. A lean context file
//! stays around [`LEAN_LINE_BUDGET`] lines and carries only what
//! a model cannot infer from the code — expensive or unusual
//! commands, generated files not to touch, boundaries, safety
//! rules, conventions that differ from the ecosystem default.
//! Everything else has a better home:
//!
//! - formatting/lint rules a tool already enforces belong in
//!   the linter/formatter config (and a hook or CI), not prose;
//! - generic clean-code advice the model already knows is dead
//!   weight — delete it (archive first if unsure);
//! - long step-by-step procedures belong in a skill that loads
//!   on demand, with a one-line pointer left behind;
//! - a rule that must *always* hold belongs in a test, a hook,
//!   or a permission — prose only makes it likely.
//!
//! `oah audit-files` ([`audit_dir`]) is the periodic check-up:
//! deterministic heuristics, no model calls, advisory only —
//! findings print, the exit code stays 0, and nothing is ever
//! edited. It complements the steering-file hygiene in
//! `discover.rs` (load-budget size, repeated lines, paragraph
//! lines for the files oah itself loads) by auditing every
//! context file a project carries, loaded by oah or not, for
//! bloat and for content that leaked in from linters, generic
//! advice, and skills.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Lean target for an always-loaded context file, in lines.
/// Past this, the file is flagged as oversize: the tail of a
/// long steering file is usually sediment, and every line
/// taxes every turn whether it still earns its place or not.
pub const LEAN_LINE_BUDGET: usize = 200;

/// A section longer than this many lines, with enough list
/// steps to look procedural, is flagged as an inline skill
/// procedure that should load on demand instead.
pub const LONG_SECTION_LINES: usize = 60;

/// Minimum list steps for a long section to count as procedural
/// rather than merely long reference material.
const PROCEDURE_MIN_STEPS: usize = 8;

/// Context files audited, as paths relative to the given
/// directory. Shallow by design: the project root plus the one
/// well-known nested location. Nested per-package context
/// files are each audited by pointing `--cwd` at their package.
pub const AGENT_FILES: &[&str] = &[
    "CLAUDE.md",
    "AGENTS.md",
    ".claude/CLAUDE.md",
    ".cursorrules",
    "GEMINI.md",
];

/// The kind of one audit finding. Stable kebab-case names via
/// [`FindingKind::as_str`] — they are printed in CLI output and
/// may be matched on by scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindingKind {
    /// More than [`LEAN_LINE_BUDGET`] lines.
    Oversize,
    /// A formatting/lint rule stated in prose that a tool
    /// config already enforces (or should).
    LintLeakage,
    /// Generic advice a model already knows; nothing
    /// project-specific to infer from it.
    GenericAdvice,
    /// The same line repeated within a file, or shared
    /// verbatim across two context files.
    DuplicateLine,
    /// A very long procedural section that belongs in an
    /// on-demand skill.
    InlineProcedure,
}

impl FindingKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            FindingKind::Oversize => "oversize",
            FindingKind::LintLeakage => "lint-leakage",
            FindingKind::GenericAdvice => "generic-advice",
            FindingKind::DuplicateLine => "duplicate-line",
            FindingKind::InlineProcedure => "inline-procedure",
        }
    }
}

/// One audit finding: what was found, where, and where the
/// content should live instead. Advice always names a
/// destination (linter, skill, test/hook/permission, archive)
/// — "delete this" alone is how useful rules get lost.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditFinding {
    pub kind: FindingKind,
    /// 1-based line number, when the finding is tied to one.
    pub line: Option<usize>,
    pub message: String,
    pub advice: String,
}

/// The audit of one context file.
#[derive(Debug, Clone, PartialEq)]
pub struct FileAudit {
    /// Path relative to the audited directory, as displayed
    /// (e.g. `.claude/CLAUDE.md`).
    pub name: String,
    pub path: PathBuf,
    pub lines: usize,
    /// Approximate token cost of loading the file, from the
    /// same estimator the agent loop budgets with. Labelled
    /// approximate wherever it is printed.
    pub approx_tokens: u64,
    pub findings: Vec<AuditFinding>,
}

/// The audit of a directory: one entry per context file found,
/// plus warnings for files that exist but could not be read
/// (a warning, never a failure — the audit is advisory).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AuditReport {
    pub files: Vec<FileAudit>,
    pub warnings: Vec<String>,
}

impl AuditReport {
    pub fn total_findings(&self) -> usize {
        self.files.iter().map(|f| f.findings.len()).sum()
    }
}

/// Audit every known context file in `dir` (shallow — see
/// [`AGENT_FILES`]). Cross-file duplication is checked across
/// the files found: the same rule pasted into two tools'
/// context files drifts, so one copy should become a pointer
/// to the other.
pub fn audit_dir(dir: &Path) -> AuditReport {
    let mut report = AuditReport::default();
    let mut texts: Vec<String> = Vec::new();
    for rel in AGENT_FILES {
        let path = dir.join(rel);
        if !path.is_file() {
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let mut audit = audit_text(rel, &text);
                audit.path = path;
                report.files.push(audit);
                texts.push(text);
            }
            Err(e) => report
                .warnings
                .push(format!("{rel} exists but could not be read: {e}")),
        }
    }
    add_cross_file_duplicates(&mut report.files, &texts);
    report
}

/// Audit one context file's text. Pure and deterministic, so
/// the heuristics are unit-testable without a filesystem.
/// `name` is the display name; the returned `path` is just
/// `name` until [`audit_dir`] replaces it with the real path.
pub fn audit_text(name: &str, text: &str) -> FileAudit {
    let lines: Vec<&str> = text.lines().collect();
    let mut findings = Vec::new();

    if lines.len() > LEAN_LINE_BUDGET {
        findings.push(AuditFinding {
            kind: FindingKind::Oversize,
            line: None,
            message: format!(
                "{} lines (lean budget ~{LEAN_LINE_BUDGET}), ~{} tokens loaded every turn",
                lines.len(),
                crate::types::estimate_text_tokens(text)
            ),
            advice: "keep only what a model cannot infer — expensive commands, \
                     generated files, boundaries, safety rules, unusual conventions; \
                     move the rest to a skill, doc, or linter config, and archive \
                     before deleting anything you are unsure about"
                .to_string(),
        });
    }

    let fenced = fenced_lines(&lines);
    for (i, line) in lines.iter().enumerate() {
        if fenced[i] || is_heading(line) {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(hit) = lint_leakage(&lower) {
            findings.push(AuditFinding {
                kind: FindingKind::LintLeakage,
                line: Some(i + 1),
                message: format!("formatting/lint rule in prose ({hit}): {}", preview(line)),
                advice: "a linter/formatter config enforces this mechanically — \
                         move it there (plus a hook or CI check) and drop the prose; \
                         keep only the pointer if the tool choice itself is unusual"
                    .to_string(),
            });
        } else if let Some(hit) = generic_advice(line, &lower) {
            findings.push(AuditFinding {
                kind: FindingKind::GenericAdvice,
                line: Some(i + 1),
                message: format!("generic advice ({hit}): {}", preview(line)),
                advice: "the model already knows this and nothing here is \
                         project-specific — archive, then delete; if it must always \
                         hold, enforce it with a test, hook, or permission instead"
                    .to_string(),
            });
        }
    }

    findings.extend(duplicate_findings(&lines, &fenced));
    findings.extend(procedure_findings(&lines, &fenced));

    FileAudit {
        name: name.to_string(),
        path: PathBuf::from(name),
        lines: lines.len(),
        approx_tokens: crate::types::estimate_text_tokens(text),
        findings,
    }
}

/// Lines inside (or delimiting) a fenced code block. Commands
/// in fences are usually the valuable, non-inferable content,
/// so line-level heuristics skip them.
fn fenced_lines(lines: &[&str]) -> Vec<bool> {
    let mut out = Vec::with_capacity(lines.len());
    let mut inside = false;
    for line in lines {
        let fence = line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~");
        out.push(inside || fence);
        if fence {
            inside = !inside;
        }
    }
    out
}

fn is_heading(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('#') && t.trim_start_matches('#').starts_with(' ')
}

/// Short single-line preview of a flagged line.
fn preview(line: &str) -> String {
    let t = line.trim();
    let mut s: String = t.chars().take(72).collect();
    if t.chars().count() > 72 {
        s.push('…');
    }
    format!("\"{s}\"")
}

/// Formatting/lint rules restated in prose. Patterns are
/// deliberately specific (indentation, quote style, import
/// order, …): a line that merely *mentions* a formatter is
/// often a boundary ("never run the formatter over
/// `generated/`") and must not be flagged. Lines saying a tool
/// already enforces the rule are pointers, not leakage.
fn lint_leakage(lower: &str) -> Option<&'static str> {
    if lower.contains("enforced by") || lower.contains("enforces") {
        return None;
    }
    const PATTERNS: &[&str] = &[
        "indent",
        "trailing whitespace",
        "trailing comma",
        "line length",
        "max line",
        "maximum line",
        "wrap lines at",
        "columns wide",
        "semicolon",
        "single quotes",
        "double quotes",
        "quote style",
        "import order",
        "sort imports",
        "sorted imports",
        "camelcase",
        "snake_case",
        "pascalcase",
        "kebab-case",
        "brace style",
        "blank line",
        "final newline",
        "end files with a newline",
        "formatted with",
        "format with",
        "formatting is handled",
        "linted with",
    ];
    PATTERNS.iter().copied().find(|p| lower.contains(p))
}

/// Generic clean-code advice: true everywhere, inferable
/// nowhere in particular, so it pays context rent for nothing.
/// A line carrying a backticked identifier or path is making a
/// project-specific claim and is left alone.
fn generic_advice(line: &str, lower: &str) -> Option<&'static str> {
    if line.contains('`') {
        return None;
    }
    const PATTERNS: &[&str] = &[
        "write clean code",
        "clean code",
        "best practices",
        "keep functions small",
        "small functions",
        "meaningful names",
        "descriptive names",
        "clear variable names",
        "readable code",
        "maintainable code",
        "handle errors properly",
        "proper error handling",
        "avoid duplication",
        "don't repeat yourself",
        "do not repeat yourself",
        "single responsibility",
        "solid principles",
        "keep it simple",
        "think before coding",
        "use common sense",
        "high quality code",
        "high-quality code",
        "well-documented code",
        "document your code",
        "comment your code",
        "refactor regularly",
        "consistent style",
        "write efficient code",
        "performant code",
        "secure code",
        "always write tests",
        "write unit tests for",
    ];
    PATTERNS.iter().copied().find(|p| lower.contains(p))
}

/// Normalised form of a line for duplicate detection: trimmed,
/// bullet marker stripped, whitespace collapsed, lowercased.
/// `None` for lines too short or too structural to count.
fn normalised(line: &str) -> Option<String> {
    let mut t = line.trim();
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(marker) {
            t = rest.trim_start();
            break;
        }
    }
    if t.len() < 12 || t.starts_with('#') || t.starts_with('|') || t.starts_with("---") {
        return None;
    }
    Some(
        t.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase(),
    )
}

/// The same line twice in one file: the rule was re-added
/// instead of the original being found, and the two copies
/// will drift. One finding per duplicated line, naming every
/// occurrence.
fn duplicate_findings(lines: &[&str], fenced: &[bool]) -> Vec<AuditFinding> {
    let mut seen: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, line) in lines.iter().enumerate() {
        if fenced[i] {
            continue;
        }
        if let Some(norm) = normalised(line) {
            seen.entry(norm).or_default().push(i + 1);
        }
    }
    let mut dups: Vec<(usize, String, Vec<usize>)> = seen
        .into_iter()
        .filter(|(_, at)| at.len() >= 2)
        .map(|(norm, at)| (at[0], norm, at))
        .collect();
    dups.sort();
    dups.into_iter()
        .map(|(first, norm, at)| AuditFinding {
            kind: FindingKind::DuplicateLine,
            line: Some(first),
            message: format!(
                "line repeated {} times (lines {}): {}",
                at.len(),
                at.iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                preview(&norm)
            ),
            advice: "keep one copy where a reader looks for it; archive, then \
                     delete the rest before the copies drift apart"
                .to_string(),
        })
        .collect()
}

/// Lines shared verbatim between two context files, aggregated
/// to one finding per file pair (attached to the later file):
/// two tools' files carrying the same rules is duplication
/// that drifts, however reasonable each copy looks alone.
fn add_cross_file_duplicates(files: &mut [FileAudit], texts: &[String]) {
    let line_sets: Vec<std::collections::HashSet<String>> = texts
        .iter()
        .map(|text| {
            let lines: Vec<&str> = text.lines().collect();
            let fenced = fenced_lines(&lines);
            lines
                .iter()
                .enumerate()
                .filter(|(i, _)| !fenced[*i])
                .filter_map(|(_, line)| normalised(line))
                .collect()
        })
        .collect();
    for j in 0..files.len() {
        for i in 0..j {
            let shared: Vec<&String> = line_sets[i].intersection(&line_sets[j]).collect();
            if shared.len() >= 3 {
                let example = shared.iter().min().expect("non-empty");
                let (earlier, later) = (files[i].name.clone(), files[j].name.clone());
                files[j].findings.push(AuditFinding {
                    kind: FindingKind::DuplicateLine,
                    line: None,
                    message: format!(
                        "{} lines duplicated verbatim from {earlier} (e.g. {}), \
                         so {later} and {earlier} will drift",
                        shared.len(),
                        preview(example)
                    ),
                    advice: "keep the rules in one file and leave a one-line \
                             pointer in the other; archive before deleting either copy"
                        .to_string(),
                });
            }
        }
    }
}

/// A list step: bullet or numbered item.
fn is_step(line: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with("- ") || t.starts_with("* ") || t.starts_with("+ ") {
        return true;
    }
    let digits: usize = t.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && (t[digits..].starts_with(". ") || t[digits..].starts_with(") "))
}

/// Very long sections that read as step-by-step procedures:
/// skill content inlined into an always-loaded file. Length
/// alone is not flagged — long reference material (a command
/// table, a boundary list) can earn its place; length plus
/// procedural density is the signal.
fn procedure_findings(lines: &[&str], fenced: &[bool]) -> Vec<AuditFinding> {
    // (heading, start line 1-based, line count, step count)
    let mut sections: Vec<(String, usize, usize, usize)> =
        vec![("(preamble)".to_string(), 1, 0, 0)];
    for (i, line) in lines.iter().enumerate() {
        if !fenced[i] && is_heading(line) {
            sections.push((line.trim().to_string(), i + 1, 0, 0));
        }
        let cur = sections.last_mut().expect("preamble exists");
        cur.2 += 1;
        if !fenced[i] && is_step(line) {
            cur.3 += 1;
        }
    }
    sections
        .into_iter()
        .filter(|(_, _, count, steps)| *count > LONG_SECTION_LINES && *steps >= PROCEDURE_MIN_STEPS)
        .map(|(heading, start, count, steps)| AuditFinding {
            kind: FindingKind::InlineProcedure,
            line: Some(start),
            message: format!(
                "section {heading:?} runs {count} lines with {steps} list steps — \
                 a procedure inlined in an always-loaded file"
            ),
            advice: "move the procedure into a skill that loads on demand and \
                     leave a one-line pointer here; archive the section before \
                     removing it"
                .to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("oah-agentfiles-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }

    fn kinds(audit: &FileAudit) -> Vec<FindingKind> {
        audit.findings.iter().map(|f| f.kind).collect()
    }

    #[test]
    fn lean_specific_file_is_clean() {
        // What belongs: an expensive command, a generated-file
        // boundary, an unusual convention, a formatter boundary
        // (mentioning the tool is not leakage), fenced commands.
        let text = "\
# Project

- Full suite takes ~20 min: run `cargo test --lib` while iterating.
- Never edit `src/generated/` — regenerated by `make codegen`.
- Never run the formatter over `vendor/`; it is vendored as-is.
- Errors are values here: no panics outside `main`.

```bash
# indent with whatever; this fence is a command, not a rule
make deploy-check
```
";
        let audit = audit_text("AGENTS.md", text);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert_eq!(audit.lines, 11);
        assert!(audit.approx_tokens > 0);
    }

    #[test]
    fn oversize_file_reports_lines_and_token_cost() {
        let mut text = String::from("# Rules\n\n");
        for i in 0..210 {
            text.push_str(&format!("- Rule number {i} about module {i}.\n"));
        }
        let audit = audit_text("CLAUDE.md", &text);
        let over: Vec<_> = audit
            .findings
            .iter()
            .filter(|f| f.kind == FindingKind::Oversize)
            .collect();
        assert_eq!(over.len(), 1, "{:?}", audit.findings);
        assert!(over[0].message.contains("212 lines"), "{}", over[0].message);
        assert!(over[0].message.contains("tokens"), "{}", over[0].message);
        assert!(over[0].advice.contains("archive"), "{}", over[0].advice);
        // Exactly at the budget is not oversize.
        let at_budget = "- a specific rule about the build\n".repeat(LEAN_LINE_BUDGET);
        assert!(!kinds(&audit_text("CLAUDE.md", &at_budget)).contains(&FindingKind::Oversize));
    }

    #[test]
    fn lint_and_generic_lines_flagged_with_destinations() {
        let text = "\
# Style

- Indent with 4 spaces; no trailing whitespace.
- Use single quotes and sort imports alphabetically.
- Write clean code and follow best practices.
- Keep functions small with meaningful names.
- Style is enforced by the formatter config in the repo root.
";
        let audit = audit_text("AGENTS.md", text);
        let lint: Vec<_> = audit
            .findings
            .iter()
            .filter(|f| f.kind == FindingKind::LintLeakage)
            .collect();
        assert_eq!(lint.len(), 2, "{:?}", audit.findings);
        assert_eq!(lint[0].line, Some(3));
        assert!(
            lint[0].advice.contains("linter/formatter"),
            "{}",
            lint[0].advice
        );
        let generic: Vec<_> = audit
            .findings
            .iter()
            .filter(|f| f.kind == FindingKind::GenericAdvice)
            .collect();
        assert_eq!(generic.len(), 2, "{:?}", audit.findings);
        assert!(
            generic[0].advice.contains("archive"),
            "{}",
            generic[0].advice
        );
        assert!(generic[0].advice.contains("test, hook, or permission"));
        // The "enforced by" pointer line is not flagged at all.
        assert!(audit.findings.iter().all(|f| f.line != Some(7)));
    }

    #[test]
    fn duplicated_lines_flagged_once_with_all_locations() {
        let text = "\
# Rules

- Always run the full test suite before handoff.
- The deploy key lives in the vault, never in the repo.
- always run the full test suite before handoff.
";
        let audit = audit_text("AGENTS.md", text);
        let dups: Vec<_> = audit
            .findings
            .iter()
            .filter(|f| f.kind == FindingKind::DuplicateLine)
            .collect();
        assert_eq!(dups.len(), 1, "{:?}", audit.findings);
        assert!(
            dups[0].message.contains("lines 3, 5"),
            "{}",
            dups[0].message
        );
    }

    #[test]
    fn long_procedural_section_flagged_long_reference_is_not() {
        let mut text = String::from("# Project\n\nShort intro.\n\n## Release procedure\n\n");
        for i in 0..70 {
            text.push_str(&format!("{}. Step {i} of the release dance.\n", i + 1));
        }
        text.push_str("\n## Command reference\n\n");
        for i in 0..70 {
            text.push_str(&format!(
                "The `tool-{i}` command rebuilds fixture set {i}.\n"
            ));
        }
        let audit = audit_text("CLAUDE.md", &text);
        let procs: Vec<_> = audit
            .findings
            .iter()
            .filter(|f| f.kind == FindingKind::InlineProcedure)
            .collect();
        assert_eq!(procs.len(), 1, "{:?}", audit.findings);
        assert!(
            procs[0].message.contains("Release procedure"),
            "{}",
            procs[0].message
        );
        assert!(procs[0].advice.contains("skill"), "{}", procs[0].advice);
    }

    #[test]
    fn audit_dir_discovers_shallow_files_and_cross_file_duplicates() {
        let dir = tmp();
        let shared = "\
# Rules

- The deploy key lives in the vault, never in the repo.
- Generated files under src/gen are never edited by hand.
- The full suite is expensive; run the library tests first.
";
        write(&dir.join("CLAUDE.md"), shared);
        write(&dir.join("AGENTS.md"), shared);
        write(
            &dir.join(".claude/CLAUDE.md"),
            "# Nested\n\n- One specific rule.\n",
        );
        write(&dir.join(".cursorrules"), "- Indent with tabs.\n");
        // Not a context file, and a nested one the shallow scan
        // must not reach: neither is audited.
        write(&dir.join("README.md"), "- Indent with tabs.\n");
        write(&dir.join("pkg/AGENTS.md"), "- Indent with tabs.\n");

        let report = audit_dir(&dir);
        let names: Vec<&str> = report.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "CLAUDE.md",
                "AGENTS.md",
                ".claude/CLAUDE.md",
                ".cursorrules"
            ]
        );
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        // Identical CLAUDE.md/AGENTS.md: one aggregated
        // cross-file finding on the later file, not one per line.
        let agents = &report.files[1];
        let cross: Vec<_> = agents
            .findings
            .iter()
            .filter(|f| f.message.contains("duplicated verbatim from CLAUDE.md"))
            .collect();
        assert_eq!(cross.len(), 1, "{:?}", agents.findings);
        // The nested file is clean; .cursorrules carries lint leakage.
        assert!(report.files[2].findings.is_empty(), "{:?}", report.files[2]);
        assert_eq!(kinds(&report.files[3]), [FindingKind::LintLeakage]);
        assert!(report.total_findings() >= 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn audit_dir_with_no_context_files_is_empty_not_an_error() {
        let dir = tmp();
        let report = audit_dir(&dir);
        assert!(report.files.is_empty());
        assert_eq!(report.total_findings(), 0);
        std::fs::remove_dir_all(&dir).ok();
    }
}
