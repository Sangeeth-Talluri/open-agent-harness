//! The two-axis critic (Pocock's code-review, via the skill
//! review): every review runs TWO fresh-context axes in
//! parallel and reports them side by side — never merged into
//! one verdict-shaped blob, because the axes answer different
//! questions and a merged score would hide which one failed.
//!
//! - **Standards axis** — does the code meet this repo's
//!   standards? Sources, in precedence order: the repo's own
//!   standards files discovered in-tree (`CODING_STANDARDS.md`,
//!   `CONTRIBUTING.md`, `AGENTS.md`, `.oah/standards.md`, plus
//!   the lessons-disposition standards file) OVER the shipped
//!   Fowler smell baseline (`docs/fowler-smells.md`, embedded).
//!   Smells are judgement calls: the axis must state the
//!   concrete cost in this change, not just name the smell.
//! - **Spec axis** — does the code do what the spec asked?
//!   The spec is the BuildContract; findings are missing /
//!   creep / wrong, each quoting the contract line it traces
//!   to. When no spec source exists, the axis is recorded as
//!   NOT RUN with that reason — the ship gate requires both
//!   axes to have run, so a missing spec blocks shipping
//!   honestly instead of being silently dropped.
//!
//! Each axis lands in the Agent Graph as its own Check node
//! justifying its own Verdict node (invariant 1 shape: a
//! Verdict is justified by Checks) — two axes, two verdicts,
//! never one merged node.
//!
//! This module is the deterministic core: standards discovery,
//! prompts, verdict parsing, the report, diff collection, and
//! graph recording. The agent runs live in `src/main.rs`.

use crate::graph::{Edge, EdgeType, Graph, Node, NodeType};
use anyhow::Result;
use serde_json::json;
use std::path::{Path, PathBuf};

/// The shipped Fowler smell baseline (docs/fowler-smells.md).
pub const FOWLER_BASELINE: &str = include_str!("../docs/fowler-smells.md");

/// One axis's verdict. `NotRun` carries the honest reason
/// (no spec source, no verdict line, provider error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AxisVerdict {
    Pass,
    Block,
    NotRun(String),
}

impl AxisVerdict {
    pub fn label(&self) -> String {
        match self {
            AxisVerdict::Pass => "PASS".to_string(),
            AxisVerdict::Block => "BLOCK".to_string(),
            AxisVerdict::NotRun(why) => format!("NOT RUN ({why})"),
        }
    }
    pub fn ran(&self) -> bool {
        !matches!(self, AxisVerdict::NotRun(_))
    }
}

/// One axis's report.
#[derive(Debug, Clone)]
pub struct AxisReport {
    /// "Standards" or "Spec".
    pub axis: String,
    pub verdict: AxisVerdict,
    /// The axis agent's findings text (empty when not run).
    pub findings: String,
}

/// The two-axis report, side by side, never merged.
#[derive(Debug, Clone)]
pub struct ReviewReport {
    pub standards: AxisReport,
    pub spec: AxisReport,
}

impl ReviewReport {
    /// Both axes ran (each produced a verdict).
    pub fn both_ran(&self) -> bool {
        self.standards.verdict.ran() && self.spec.verdict.ran()
    }

    /// The ship-gate rule: both axes ran AND both passed.
    /// Anything else — a block, or an axis that never ran —
    /// does not ship.
    pub fn ship_ok(&self) -> bool {
        self.standards.verdict == AxisVerdict::Pass && self.spec.verdict == AxisVerdict::Pass
    }

    /// Any axis blocked.
    pub fn any_block(&self) -> bool {
        self.standards.verdict == AxisVerdict::Block || self.spec.verdict == AxisVerdict::Block
    }

    /// `critic_passed` in the phase-gate's terms: Some(true)
    /// only when both axes ran and passed; Some(false) when an
    /// axis blocked; None when an axis never ran (the evidence
    /// is incomplete — not a pass, not a block).
    pub fn critic_passed(&self) -> Option<bool> {
        if self.any_block() {
            Some(false)
        } else if self.ship_ok() {
            Some(true)
        } else {
            None
        }
    }

    pub fn render(&self) -> String {
        let mut out = String::from("two-axis review (axes are reported side by side, never merged):\n");
        for axis in [&self.standards, &self.spec] {
            out.push_str(&format!("\n== {} axis: {}\n", axis.axis, axis.verdict.label()));
            if axis.findings.trim().is_empty() {
                out.push_str("  (no findings text)\n");
            } else {
                for line in axis.findings.lines() {
                    out.push_str(&format!("  {line}\n"));
                }
            }
        }
        out
    }
}

/// Standards sources discovered in-tree, in precedence order
/// (repo files first — they override the baseline where they
/// speak). Returns (source name, text) pairs. The lessons
/// standards file (lessons dispositions, kind `standard`) is
/// included when `lessons_dir` is given and the file exists.
pub fn discover_standards(cwd: &Path, lessons_dir: Option<&Path>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for rel in [
        "CODING_STANDARDS.md",
        "CONTRIBUTING.md",
        "AGENTS.md",
        ".oah/standards.md",
    ] {
        let path = cwd.join(rel);
        if let Ok(text) = std::fs::read_to_string(&path) {
            out.push((rel.to_string(), text));
        }
    }
    if let Some(dir) = lessons_dir {
        let path = dir.join("standards.md");
        if let Ok(text) = std::fs::read_to_string(&path) {
            out.push(("lessons standards (established dispositions)".to_string(), text));
        }
    }
    out
}

/// The working tree's diff for review: `git diff HEAD` plus the
/// names of untracked files (their content is not inlined —
/// the axis agents have read tools for those). Empty string
/// when the tree is clean or not a git repo.
pub fn diff_text(cwd: &Path) -> String {
    let mut out = String::new();
    if let Ok(output) = std::process::Command::new("git")
        .args(["-C", &cwd.to_string_lossy(), "diff", "HEAD", "--", "."])
        .output()
    {
        out.push_str(&String::from_utf8_lossy(&output.stdout));
    }
    let untracked = crate::surgical::changed_files(cwd);
    if !untracked.is_empty() {
        out.push_str("\nChanged/untracked files (per git status):\n");
        for f in untracked {
            out.push_str(&format!("- {f}\n"));
        }
    }
    const CAP: usize = 24_000;
    if out.chars().count() > CAP {
        out = out.chars().take(CAP).collect();
        out.push_str("\n[… diff truncated for the review prompt; use read tools for the rest]\n");
    }
    out
}

/// The Standards-axis prompt. `sources` are the discovered
/// standards (may be empty — then the baseline alone applies).
pub fn standards_prompt(diff: &str, sources: &[(String, String)], build_text: &str) -> String {
    let mut standards = String::new();
    if sources.is_empty() {
        standards.push_str("(no repo standards files found — the baseline below is the whole standard)\n");
    }
    for (name, text) in sources {
        standards.push_str(&format!("\n--- from {name} ---\n{text}\n"));
    }
    format!(
        "You are the Standards axis of a two-axis review. You did not write this code. \
         Judge ONLY whether the change meets the standards below — not whether it does \
         what was asked (that is the Spec axis's job, not yours).\n\n\
         REPO STANDARDS (these override the baseline where they speak):\n{standards}\n\
         SHIPPED BASELINE (Martin Fowler's smell catalogue; glosses are this project's):\n{FOWLER_BASELINE}\n\n\
         Rules: smells are judgement calls — cite the smell by name, point at the lines, \
         and state the concrete cost in THIS change, or do not raise it. Style nits the \
         standards do not mention are not findings.\n\n\
         THE DIFF:\n{diff}\n\nBUILDER'S SUMMARY:\n{build_text}\n\n\
         End with exactly one line: 'AXIS VERDICT: PASS' or 'AXIS VERDICT: BLOCK' with the reason."
    )
}

/// The Spec-axis prompt. `contract_md` is the BuildContract
/// rendered as Markdown — the spec the change is judged against.
pub fn spec_prompt(diff: &str, contract_md: &str, build_text: &str) -> String {
    format!(
        "You are the Spec axis of a two-axis review. You did not write this code. \
         Judge ONLY whether the change does what the spec (the build contract below) \
         asked — not whether the code is well written (that is the Standards axis's job).\n\n\
         Report three kinds of findings, each QUOTING the contract line it traces to:\n\
         - MISSING: required by the contract, absent or partial in the change.\n\
         - CREEP: in the change, asked for nowhere in the contract.\n\
         - WRONG: present, but contradicts the contract line quoted.\n\n\
         THE SPEC (build contract):\n{contract_md}\n\n\
         THE DIFF:\n{diff}\n\nBUILDER'S SUMMARY:\n{build_text}\n\n\
         End with exactly one line: 'AXIS VERDICT: PASS' or 'AXIS VERDICT: BLOCK' with the reason."
    )
}

/// Parse an axis verdict from the axis agent's final text.
/// Accepts the axis form (`AXIS VERDICT: PASS`) and the harness's
/// long-standing plain form (`VERDICT: PASS`). No verdict line =
/// the axis did not produce a verdict (NotRun, honestly).
pub fn parse_axis_verdict(text: &str) -> AxisVerdict {
    // The LAST verdict marker in the text wins (an agent may
    // quote an earlier draft verdict in its findings).
    // "AXIS VERDICT:" contains "VERDICT:", so one marker scan
    // covers both forms.
    let mut verdict: Option<AxisVerdict> = None;
    let mut rest = text;
    while let Some(pos) = rest.find("VERDICT:") {
        let after = rest[pos + "VERDICT:".len()..].trim_start_matches(['*', ' ']);
        if after.starts_with("PASS") {
            verdict = Some(AxisVerdict::Pass);
        } else if after.starts_with("BLOCK") {
            verdict = Some(AxisVerdict::Block);
        }
        rest = &rest[pos + "VERDICT:".len()..];
    }
    verdict.unwrap_or_else(|| {
        AxisVerdict::NotRun("the axis produced no verdict line".to_string())
    })
}

/// Record the report in the Agent Graph: per axis, one Check
/// node (the axis run) justifying one Verdict node, linked by a
/// Verifies edge — the graph keeps the axes as separate
/// verdicts, exactly as the report does.
pub fn record_in_graph(g: &mut Graph, report: &ReviewReport, label: &str) -> Result<()> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    for axis in [&report.standards, &report.spec] {
        let slug = axis.axis.to_lowercase();
        let check_id = format!("check:review-{slug}-{ts}");
        let verdict_id = format!("verdict:review-{slug}-{ts}");
        let outcome = match &axis.verdict {
            AxisVerdict::Pass => "pass",
            AxisVerdict::Block => "block",
            AxisVerdict::NotRun(_) => "not_run",
        };
        let check = Node::new(&check_id, NodeType::Check, format!("{} axis review", axis.axis))
            .with_attrs(json!({
                "kind": "review_axis",
                "axis": axis.axis,
                "outcome": outcome,
                "label": label,
                "findings": axis.findings,
            }));
        g.add_node(check)?;
        let verdict = Node::new(&verdict_id, NodeType::Verdict, format!("{}: {}", axis.axis, axis.verdict.label()))
            .with_attrs(json!({
                "kind": "review_axis",
                "axis": axis.axis,
                "value": outcome,
                "label": label,
            }));
        g.add_node(verdict)?;
        g.add_edge(Edge::new(&check_id, &verdict_id, EdgeType::Verifies))?;
    }
    Ok(())
}

/// The lessons data dir — where the disposition standards file
/// lives (written by `oah learn --apply`, read by the Standards
/// axis). Delegates to the lessons module's own default.
pub fn lessons_dir() -> Option<PathBuf> {
    crate::lessons::default_lessons_dir().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_parsing_accepts_axis_and_plain_forms() {
        assert_eq!(parse_axis_verdict("findings...\nAXIS VERDICT: PASS"), AxisVerdict::Pass);
        assert_eq!(parse_axis_verdict("VERDICT: BLOCK — misses the proof"), AxisVerdict::Block);
        assert!(matches!(parse_axis_verdict("no verdict here"), AxisVerdict::NotRun(_)));
        // The last verdict line wins (an agent may quote an
        // earlier draft verdict in its findings).
        assert_eq!(
            parse_axis_verdict("VERDICT: BLOCK\nreconsidered: VERDICT: PASS"),
            AxisVerdict::Pass
        );
    }

    #[test]
    fn report_gate_rules() {
        let mk = |v: AxisVerdict| AxisReport { axis: "X".into(), verdict: v, findings: String::new() };
        let both_pass = ReviewReport { standards: mk(AxisVerdict::Pass), spec: mk(AxisVerdict::Pass) };
        assert!(both_pass.both_ran() && both_pass.ship_ok());
        assert_eq!(both_pass.critic_passed(), Some(true));
        let one_block = ReviewReport { standards: mk(AxisVerdict::Block), spec: mk(AxisVerdict::Pass) };
        assert_eq!(one_block.critic_passed(), Some(false));
        let one_missing = ReviewReport {
            standards: mk(AxisVerdict::Pass),
            spec: mk(AxisVerdict::NotRun("no spec available".into())),
        };
        assert!(!one_missing.both_ran());
        assert_eq!(one_missing.critic_passed(), None);
        assert!(one_missing.render().contains("NOT RUN (no spec available)"));
    }

    #[test]
    fn standards_discovery_and_baseline() {
        let dir = std::env::temp_dir().join(format!("oah-review-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".oah")).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "be excellent").unwrap();
        std::fs::write(dir.join(".oah/standards.md"), "no unwrap in prod").unwrap();
        let found = discover_standards(&dir, None);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].0, "AGENTS.md");
        assert!(FOWLER_BASELINE.contains("Speculative Generality"));
        assert!(FOWLER_BASELINE.contains("Fowler"));
        let prompt = standards_prompt("diff", &found, "built");
        assert!(prompt.contains("no unwrap in prod"));
        assert!(prompt.contains("AXIS VERDICT"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn graph_recording_keeps_axes_separate() {
        let dir = std::env::temp_dir().join(format!("oah-review-g-{}", uuid::Uuid::new_v4()));
        let mut g = Graph::open_at(&dir).unwrap();
        let report = ReviewReport {
            standards: AxisReport { axis: "Standards".into(), verdict: AxisVerdict::Pass, findings: "clean".into() },
            spec: AxisReport { axis: "Spec".into(), verdict: AxisVerdict::Block, findings: "missing X".into() },
        };
        record_in_graph(&mut g, &report, "test").unwrap();
        let verdicts: Vec<&Node> = g
            .nodes()
            .iter()
            .filter(|n| n.node_type == NodeType::Verdict)
            .collect();
        assert_eq!(verdicts.len(), 2);
        assert_eq!(g.edges().iter().filter(|e| e.edge_type == EdgeType::Verifies).count(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }
}
