//! Grilling (Pocock's grilling / grill-with-docs, via the skill
//! review): settle a decision tree one frontier at a time.
//!
//! The model proposes a tree of decisions up front — each
//! decision has a recommended answer and may be blocked by
//! other decisions. The session then works the *frontier*:
//! every round asks ALL currently-unblocked decisions at once
//! (never one-at-a-time down a chain — later questions depend
//! on earlier answers, and asking the whole frontier is what
//! keeps the rounds honest). Decisions of kind `fact` are not
//! asked at all: they are delegated to a subagent that goes and
//! finds out. When the frontier empties, the settled tree is
//! written as a BuildContract file — the grill's output is a
//! spec, not a chat transcript.
//!
//! This module is the deterministic core: the tree type, its
//! validation (unknown blockers and cycles are hard errors, as
//! in the swarm frontier), frontier computation, the prompt
//! that asks a model for a tree, tree parsing, and the contract
//! rendering. The interactive rounds live in the chat REPL
//! (`/grill <topic>` in `src/main.rs`).

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// One decision in the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// Short slug, unique within the tree ("storage", "idp").
    pub id: String,
    pub question: String,
    /// The recommended answer, attached to the question so the
    /// human can accept it with one keystroke.
    #[serde(default)]
    pub recommended: String,
    /// `decision` — the human settles it. `fact` — delegated to
    /// a subagent; never asked.
    #[serde(default = "default_kind")]
    pub kind: String,
    /// Ids of decisions that must settle before this one is
    /// asked (blocking edges; the frontier is what remains).
    #[serde(default)]
    pub blocked_by: Vec<String>,
    /// The settled answer, once known.
    #[serde(default)]
    pub answer: Option<String>,
}

fn default_kind() -> String {
    "decision".to_string()
}

/// A whole decision tree for one topic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionTree {
    pub topic: String,
    pub decisions: Vec<Decision>,
}

impl DecisionTree {
    pub fn validate(&self) -> Result<()> {
        if self.decisions.is_empty() {
            return Err(anyhow!("decision tree for '{}' has no decisions", self.topic));
        }
        let ids: HashSet<&str> = self.decisions.iter().map(|d| d.id.as_str()).collect();
        if ids.len() != self.decisions.len() {
            return Err(anyhow!("decision tree has duplicate decision ids"));
        }
        for d in &self.decisions {
            if d.kind != "decision" && d.kind != "fact" {
                return Err(anyhow!(
                    "decision '{}' has kind '{}' — must be \"decision\" or \"fact\"",
                    d.id,
                    d.kind
                ));
            }
            for b in &d.blocked_by {
                if b == &d.id {
                    return Err(anyhow!("decision '{}' blocks itself", d.id));
                }
                if !ids.contains(b.as_str()) {
                    return Err(anyhow!(
                        "decision '{}' is blocked by unknown decision '{b}'",
                        d.id
                    ));
                }
            }
        }
        // Cycle check (same shape as the swarm frontier's).
        let index: std::collections::HashMap<&str, usize> = self
            .decisions
            .iter()
            .enumerate()
            .map(|(i, d)| (d.id.as_str(), i))
            .collect();
        #[derive(Clone, Copy, PartialEq)]
        enum Mark {
            Visiting,
            Done,
        }
        let mut marks: Vec<Option<Mark>> = vec![None; self.decisions.len()];
        fn visit(
            tree: &DecisionTree,
            index: &std::collections::HashMap<&str, usize>,
            marks: &mut Vec<Option<Mark>>,
            i: usize,
        ) -> Result<()> {
            match marks[i] {
                Some(Mark::Done) => return Ok(()),
                Some(Mark::Visiting) => {
                    return Err(anyhow!(
                        "decision tree has a blocking cycle involving '{}'",
                        tree.decisions[i].id
                    ))
                }
                None => {}
            }
            marks[i] = Some(Mark::Visiting);
            for b in &tree.decisions[i].blocked_by {
                visit(tree, index, marks, index[b.as_str()])?;
            }
            marks[i] = Some(Mark::Done);
            Ok(())
        }
        for i in 0..self.decisions.len() {
            visit(self, &index, &mut marks, i)?;
        }
        Ok(())
    }

    /// The current frontier: unsettled decisions whose blockers
    /// are all settled. The REPL asks the whole frontier per
    /// round.
    pub fn frontier(&self) -> Vec<&Decision> {
        let settled: HashSet<&str> = self
            .decisions
            .iter()
            .filter(|d| d.answer.is_some())
            .map(|d| d.id.as_str())
            .collect();
        self.decisions
            .iter()
            .filter(|d| d.answer.is_none())
            .filter(|d| d.blocked_by.iter().all(|b| settled.contains(b.as_str())))
            .collect()
    }

    pub fn is_complete(&self) -> bool {
        self.decisions.iter().all(|d| d.answer.is_some())
    }

    pub fn settle(&mut self, id: &str, answer: &str) -> Result<()> {
        let d = self
            .decisions
            .iter_mut()
            .find(|d| d.id == id)
            .ok_or_else(|| anyhow!("no decision '{id}'"))?;
        d.answer = Some(answer.to_string());
        Ok(())
    }

    /// Render the settled tree as a BuildContract Markdown file:
    /// the decisions become the contract's constraints, each
    /// quoting its question — a spec the build phases can run
    /// against, and the review phase's Spec axis can quote.
    pub fn render_contract(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("# Build contract — grilled: {}\n\n", self.topic));
        out.push_str("## Result\n\n");
        out.push_str(&format!(
            "Deliver: {} — with every decision below settled as recorded.\n\n",
            self.topic
        ));
        out.push_str("## Inputs\n\n- The settled decision tree from the grilling session (this file).\n\n");
        out.push_str("## Constraints\n\n");
        for d in &self.decisions {
            match &d.answer {
                Some(a) => out.push_str(&format!("- {} → {a}\n", d.question)),
                None => out.push_str(&format!("- {} → (unsettled)\n", d.question)),
            }
        }
        out.push_str("\n## Ownership\n\n- (to be declared before build): unassigned\n\n");
        out.push_str("## Proof\n\n- (declare the checks that prove the result)\n\n");
        out.push_str("## Decisions\n\n");
        for d in &self.decisions {
            out.push_str(&format!("### {}\n\n", d.id));
            out.push_str(&format!("- Question: {}\n", d.question));
            if !d.recommended.is_empty() {
                out.push_str(&format!("- Recommended: {}\n", d.recommended));
            }
            out.push_str(&format!("- Kind: {}\n", d.kind));
            if let Some(a) = &d.answer {
                out.push_str(&format!("- Settled: {a}\n"));
            }
            out.push('\n');
        }
        out
    }
}

/// The prompt that asks a model for a decision tree on a topic.
pub fn grill_prompt(topic: &str) -> String {
    format!(
        "You are setting up a grilling session on this topic:\n\n{topic}\n\n\
         Map the decision tree: every decision that must be settled before work can start, \
         in dependency order. For each decision give a short slug id, the question, your \
         RECOMMENDED answer (one line), and the ids of decisions that must settle first \
         (blocked_by). Mark a decision \"kind\": \"fact\" when it is not a judgement call \
         but something that can be found out (a version, a limit, an existing behaviour) — \
         facts are delegated, never asked. Everything else is \"kind\": \"decision\".\n\n\
         Reply with ONLY a JSON object, no prose:\n\
         {{\"decisions\": [{{\"id\": \"slug\", \"question\": \"...\", \"recommended\": \"...\", \
         \"kind\": \"decision\", \"blocked_by\": []}}]}}"
    )
}

/// Parse a decision tree out of a model reply (the JSON object
/// may be fenced or embedded in prose).
pub fn parse_tree(topic: &str, text: &str) -> Result<DecisionTree> {
    let start = text
        .find('{')
        .ok_or_else(|| anyhow!("grill reply contains no JSON object"))?;
    let end = text
        .rfind('}')
        .ok_or_else(|| anyhow!("grill reply contains no JSON object"))?;
    let value: serde_json::Value = serde_json::from_str(&text[start..=end])
        .map_err(|e| anyhow!("grill reply is not valid JSON: {e}"))?;
    let decisions: Vec<Decision> = serde_json::from_value(
        value
            .get("decisions")
            .cloned()
            .ok_or_else(|| anyhow!("grill reply has no \"decisions\" array"))?,
    )
    .map_err(|e| anyhow!("grill decisions do not parse: {e}"))?;
    let tree = DecisionTree {
        topic: topic.to_string(),
        decisions,
    };
    tree.validate()?;
    Ok(tree)
}

/// A filesystem-safe slug for the contract filename.
pub fn slugify(topic: &str) -> String {
    let mut out = String::new();
    for c in topic.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "session".to_string()
    } else {
        out.chars().take(48).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(id: &str, blocked_by: &[&str]) -> Decision {
        Decision {
            id: id.into(),
            question: format!("Q {id}?"),
            recommended: "rec".into(),
            kind: "decision".into(),
            blocked_by: blocked_by.iter().map(|s| s.to_string()).collect(),
            answer: None,
        }
    }

    #[test]
    fn frontier_rounds_and_completion() {
        let mut tree = DecisionTree {
            topic: "t".into(),
            decisions: vec![
                decision("a", &[]),
                decision("b", &["a"]),
                decision("c", &[]),
            ],
        };
        tree.validate().unwrap();
        let f: Vec<&str> = tree.frontier().iter().map(|d| d.id.as_str()).collect();
        assert_eq!(f, vec!["a", "c"]);
        tree.settle("a", "yes").unwrap();
        let f: Vec<&str> = tree.frontier().iter().map(|d| d.id.as_str()).collect();
        assert_eq!(f, vec!["b", "c"]);
        tree.settle("b", "no").unwrap();
        tree.settle("c", "maybe").unwrap();
        assert!(tree.is_complete());
        let contract = tree.render_contract();
        assert!(contract.contains("## Decisions"));
        assert!(contract.contains("Q a? → yes"));
        // The rendered contract parses as a BuildContract.
        crate::orchestrator::BuildContract::parse(&contract).unwrap();
    }

    #[test]
    fn tree_validation_and_parsing() {
        let cyclic = DecisionTree {
            topic: "t".into(),
            decisions: vec![decision("x", &["y"]), decision("y", &["x"])],
        };
        assert!(cyclic.validate().is_err());
        let text = "prose before {\"decisions\": [{\"id\": \"a\", \"question\": \"Q?\", \"recommended\": \"r\", \"kind\": \"fact\", \"blocked_by\": []}]} prose after";
        let tree = parse_tree("topic", text).unwrap();
        assert_eq!(tree.decisions[0].kind, "fact");
        assert_eq!(slugify("Hello, World! 2026"), "hello-world-2026");
        assert_eq!(slugify("!!!"), "session");
    }
}
