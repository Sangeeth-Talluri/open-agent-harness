//! `oah diagnose`: the diagnosing-bugs discipline as a harness
//! workflow (Pocock's diagnosing-bugs, via the skill review).
//!
//! The phases, in order, none skippable:
//!
//! 1. **Preflight** — the check must be RED before anything is
//!    spent (shared with `oah loop`: `looping::preflight_check`).
//!    A passing or unrunnable check refuses the run.
//! 2. **Minimise** — the agent cuts the failing case down,
//!    re-running the check after every cut; the cuts are part of
//!    its report.
//! 3. **Hypothesise** — 3–5 falsifiable hypotheses, emitted in a
//!    machine-readable block; each lands in the Agent Graph as
//!    a node linked to the Failure it explains.
//! 4. **Instrument** — tagged probes only: every debug line
//!    carries this run's `[DEBUG-xxxx]` tag, one variable at a
//!    time.
//! 5. **Fix** — the fix plus a regression test at a correct
//!    seam. If no correct seam exists, THAT is the headline
//!    result, not a footnote.
//! 6. **Cleanup** — the harness itself re-runs the check (must
//!    pass) and greps the tree for the tag (must be gone). The
//!    winning hypothesis goes into the commit message the run
//!    proposes and into a lesson candidate.
//!
//! Diagnose does NOT commit the user's code: it prints a
//! ready-to-paste commit-message line. Committing is a human
//! act (and `git commit` may sit behind the human-only gate).

use crate::graph::{Edge, EdgeType, Graph, Node, NodeType};
use anyhow::Result;
use serde_json::json;
use std::path::Path;

/// One falsifiable hypothesis from the agent's HYPOTHESES block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hypothesis {
    /// "H1", "H2", …
    pub id: String,
    pub statement: String,
    /// What the world looks like if this hypothesis is right —
    /// the falsifiable part.
    pub prediction: String,
}

/// This run's instrumentation tag: `[DEBUG-xxxx]`. The cleanup
/// phase greps for exactly this string.
pub fn new_debug_tag() -> String {
    let id = uuid::Uuid::new_v4().to_string();
    format!("DEBUG-{}", &id[..4])
}

/// The phased-discipline prompt for the diagnose agent run.
pub fn diagnose_prompt(symptom: &str, check_cmd: &str, tag: &str, red_output: &str) -> String {
    format!(
        "You are diagnosing a bug. Follow this discipline exactly; do not skip phases.\n\n\
         SYMPTOM: {symptom}\n\
         CHECK (must fail now, must pass when fixed): {check_cmd}\n\n\
         The check currently fails with:\n{red_output}\n\n\
         PHASE 1 — MINIMISE. Cut the failing case down to the smallest reproduction that \
         still fails. Re-run the check after every cut and keep only cuts that keep it red. \
         Report each cut you made.\n\n\
         PHASE 2 — HYPOTHESES. Before touching code, emit a block in exactly this form:\n\
         HYPOTHESES:\n\
         H1: <statement> — predicts: <what will be observed if this is right>\n\
         H2: ...\n\
         (3 to 5 hypotheses, each falsifiable.)\n\n\
         PHASE 3 — INSTRUMENT. Test the hypotheses one variable at a time. Every debug \
         print/log you add MUST carry the tag [{tag}] so it can be removed mechanically. \
         Never add untagged debugging.\n\n\
         PHASE 4 — FIX. Fix the root cause the evidence supports, and add a regression \
         test at a correct seam (a test that exercises the real behaviour through a public \
         interface, not a copy of the implementation). If NO correct seam exists for a \
         regression test, say so as your headline result: 'NO CORRECT SEAM: <why>'.\n\n\
         PHASE 5 — CLEANUP. Remove every [{tag}] line you added. Re-run the check; it \
         must pass.\n\n\
         End your reply with exactly one line: 'WINNING HYPOTHESIS: H<n>' naming the \
         hypothesis the evidence confirmed."
    )
}

/// Parse the HYPOTHESES block out of the agent's reply. Tolerant
/// of surrounding prose; strict about the per-line shape
/// (`H<n>: <statement> — predicts: <prediction>`; the prediction
/// half is optional in parsing but its absence is visible in the
/// parsed result).
pub fn parse_hypotheses(text: &str) -> Vec<Hypothesis> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        let line = line.trim();
        if line.eq_ignore_ascii_case("HYPOTHESES:") {
            in_block = true;
            continue;
        }
        if !in_block {
            continue;
        }
        // A line like "H2: ..." continues the block; anything
        // else ends it.
        let Some(rest) = line.strip_prefix('H') else { break };
        let Some((num, tail)) = rest.split_once(':') else { break };
        if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) {
            break;
        }
        let (statement, prediction) = match tail.split_once("— predicts:") {
            Some((s, p)) => (s.trim().to_string(), p.trim().to_string()),
            None => match tail.split_once("- predicts:") {
                Some((s, p)) => (s.trim().to_string(), p.trim().to_string()),
                None => (tail.trim().to_string(), String::new()),
            },
        };
        out.push(Hypothesis {
            id: format!("H{num}"),
            statement,
            prediction,
        });
    }
    out
}

/// Parse the `WINNING HYPOTHESIS: H<n>` line.
pub fn parse_winning(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("WINNING HYPOTHESIS:") {
            let id = rest.trim().trim_end_matches('.').to_string();
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    None
}

/// Files under `cwd` still containing the debug tag (the cleanup
/// proof). Skips `.git`, `target`, and `node_modules`; reads
/// files as lossy UTF-8, which is sufficient for a tag search.
pub fn tag_leftovers(cwd: &Path, tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(dir: &Path, cwd: &Path, tag: &str, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if matches!(name.as_str(), ".git" | "target" | "node_modules") {
                    continue;
                }
                walk(&path, cwd, tag, out);
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                if text.contains(tag) {
                    out.push(
                        path.strip_prefix(cwd)
                            .unwrap_or(&path)
                            .display()
                            .to_string(),
                    );
                }
            }
        }
    }
    walk(cwd, cwd, tag, &mut out);
    out.sort();
    out
}

/// Record the diagnosis in the Agent Graph: one Failure node
/// for the symptom, one Task node per hypothesis (attrs carry
/// `kind = "hypothesis"` — hypotheses ride the paper's Task row
/// rather than inventing a node type), each linked to the
/// Failure, the winner marked. Returns the Failure node id.
pub fn record_in_graph(
    g: &mut Graph,
    symptom: &str,
    check_cmd: &str,
    hypotheses: &[Hypothesis],
    winning: Option<&str>,
) -> Result<String> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let failure_id = format!("failure:diagnose-{ts}");
    let failure = Node::new(&failure_id, NodeType::Failure, symptom).with_attrs(json!({
        "kind": "diagnosis",
        "signature": symptom,
        "stage": "diagnose",
        "check": check_cmd,
    }));
    g.add_node(failure)?;
    for h in hypotheses {
        let id = format!("{failure_id}:{}", h.id.to_lowercase());
        let node = Node::new(&id, NodeType::Task, &h.statement).with_attrs(json!({
            "kind": "hypothesis",
            "hypothesis_id": h.id,
            "statement": h.statement,
            "prediction": h.prediction,
            "winning": winning == Some(h.id.as_str()),
        }));
        g.add_node(node)?;
        g.add_edge(Edge::new(&id, &failure_id, EdgeType::Dependency))?;
    }
    Ok(failure_id)
}

/// The ready-to-paste commit message line. Diagnose never
/// commits user code itself.
pub fn commit_message(symptom: &str, winning: Option<&Hypothesis>) -> String {
    match winning {
        Some(h) => format!("fix: {symptom} — root cause ({}): {}", h.id, h.statement),
        None => format!("fix: {symptom}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hypotheses_block_and_winner() {
        let text = "Some prose.\n\nHYPOTHESES:\nH1: The cache key omits the tenant — predicts: two tenants share an entry\nH2: The clock skews — predicts: failures cluster at minute boundaries\nH3: No prediction half\n\nMore prose.\nWINNING HYPOTHESIS: H2\n";
        let hs = parse_hypotheses(text);
        assert_eq!(hs.len(), 3);
        assert_eq!(hs[0].id, "H1");
        assert_eq!(hs[0].prediction, "two tenants share an entry");
        assert_eq!(hs[2].prediction, "");
        assert_eq!(parse_winning(text).as_deref(), Some("H2"));
        assert!(parse_hypotheses("no block here").is_empty());
        assert!(parse_winning("nothing").is_none());
    }

    #[test]
    fn tag_leftovers_finds_planted_tags() {
        let dir = std::env::temp_dir().join(format!("oah-diag-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn x() { println!(\"[DEBUG-ab12] hi\"); }").unwrap();
        std::fs::write(dir.join("src/b.rs"), "fn y() {}").unwrap();
        let found = tag_leftovers(&dir, "DEBUG-ab12");
        assert_eq!(found, vec!["src/a.rs".to_string()]);
        assert!(tag_leftovers(&dir, "DEBUG-zzzz").is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn graph_recording_links_hypotheses_to_failure() {
        let dir = std::env::temp_dir().join(format!("oah-diag-g-{}", uuid::Uuid::new_v4()));
        let mut g = Graph::open_at(&dir).unwrap();
        let hs = vec![
            Hypothesis { id: "H1".into(), statement: "s1".into(), prediction: "p1".into() },
            Hypothesis { id: "H2".into(), statement: "s2".into(), prediction: "p2".into() },
        ];
        let fid = record_in_graph(&mut g, "it broke", "cargo test", &hs, Some("H2")).unwrap();
        assert!(g.node(&fid).is_some());
        let h2 = g.node(&format!("{fid}:h2")).unwrap();
        assert_eq!(h2.attrs["winning"], json!(true));
        assert_eq!(g.edges().len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn commit_message_names_the_root_cause() {
        let h = Hypothesis { id: "H1".into(), statement: "the key omits tenant".into(), prediction: "".into() };
        assert_eq!(
            commit_message("login fails", Some(&h)),
            "fix: login fails — root cause (H1): the key omits tenant"
        );
        assert_eq!(commit_message("login fails", None), "fix: login fails");
        assert!(new_debug_tag().starts_with("DEBUG-"));
    }
}
