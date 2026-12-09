//! The session tool-output index: every tool result of a run,
//! kept searchable beside the session.
//!
//! Long runs produce far more tool output than fits in the
//! context window: a build log, a big file read, a search with
//! forty hits. Once the conversation moves on (or compaction
//! trims it), that output is gone — the model either re-runs
//! the command or works from memory. This module is the middle
//! ground: when the index is attached to a session
//! (`[context] tool_index = true`, `--tool-index`, and on by
//! default in `oah auto`), the agent loop appends every tool
//! result to a JSONL store beside the session file
//! (`<session>.toolindex.jsonl` — the same JSONL idiom as the
//! session, memory and graph stores) and offers a
//! `search_outputs` tool that finds earlier outputs by keyword
//! and returns bounded excerpts.
//!
//! The index is deliberately dumb: append on write, token-overlap
//! search on read (the `memory.rs` retrieval, no embeddings).
//! Stored outputs are tail-capped so one runaway command cannot
//! bloat the store, and search results are bounded the same way
//! tool results are. Recording is best-effort — a failed append
//! never fails the run. The store lives beside the session, so
//! it inherits the session's own lifetime; nothing in it is read
//! or written outside the session directory. Subagents do not
//! inherit the index — it belongs to the top-level session, like
//! the scratchpad; a parent that wants a child to know an output
//! puts it in the child's task text.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::tools::ToolOutput;
use crate::types::ToolDef;

pub const TOOL_INDEX_TOOL_NAME: &str = "search_outputs";

/// Cap on one stored tool output. Big enough to hold a useful
/// build log or file read, small enough that a hundred records
/// stay a few megabytes.
pub const MAX_STORED_OUTPUT_CHARS: usize = 16_000;

/// Cap on the stored rendering of a call's input (enough to
/// recognise the call: the command, the path, the pattern).
pub const MAX_STORED_INPUT_CHARS: usize = 600;

/// Default and maximum number of hits one search returns.
pub const DEFAULT_SEARCH_LIMIT: usize = 5;
pub const MAX_SEARCH_LIMIT: usize = 20;

/// Cap on one hit's excerpt and on the whole search result.
pub const EXCERPT_MAX_CHARS: usize = 600;
pub const RESULT_MAX_CHARS: usize = 6_000;

/// One indexed tool result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexRecord {
    /// Unix seconds when the result was recorded.
    pub ts: u64,
    /// The tool that produced the output (`bash`, `read`, …).
    pub tool: String,
    /// The call's input, compact JSON, tail-capped.
    pub input: String,
    /// The result text, tail-capped.
    pub output: String,
    pub is_error: bool,
}

/// The index path for a session file: `<session>.toolindex.jsonl`
/// beside it (the auto state uses the same suffixing rule).
pub fn path_for_session(session_path: &Path) -> PathBuf {
    let mut name = session_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "session.jsonl".to_string());
    name.push_str(".toolindex.jsonl");
    session_path.with_file_name(name)
}

/// The `search_outputs` tool definition (offered by the agent
/// loop when an index is attached to the session, like the
/// scratchpad tool — it is bound to the session, not the
/// workspace, so it does not live in the tool registry).
pub fn tool_index_tool_def() -> ToolDef {
    ToolDef {
        name: TOOL_INDEX_TOOL_NAME.to_string(),
        description: "Search this session's earlier tool outputs by keyword. Every tool result of this run is indexed as it happens; use this instead of re-running a command or re-reading a file when you need output you already saw (a build log, a long listing, an earlier search). Returns bounded excerpts of the best-matching outputs, newest first among equals.".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Keywords to search for in earlier tool outputs (tool names, commands, paths and output text all count)."},
                "limit": {"type": "integer", "description": "Maximum hits to return (default 5, max 20)."}
            },
            "required": ["query"]
        }),
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn tail_cap(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}\n[…{total} chars in full; the index kept the first {max}]")
}

/// Append one tool result to the index. Best-effort by design:
/// the caller is the agent loop, and an index write must never
/// fail a run — errors are swallowed here, once, on purpose.
pub fn record(path: &Path, tool: &str, input: &Value, output: &str, is_error: bool) {
    let rec = IndexRecord {
        ts: now_secs(),
        tool: tool.to_string(),
        input: tail_cap(&input.to_string(), MAX_STORED_INPUT_CHARS),
        output: tail_cap(output, MAX_STORED_OUTPUT_CHARS),
        is_error,
    };
    let Ok(line) = serde_json::to_string(&rec) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Load every record in an index file. A missing file is an
/// empty index; a torn last line (a killed run) is skipped, not
/// fatal — the same rule the session loader applies.
pub fn load(path: &Path) -> Vec<IndexRecord> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str::<IndexRecord>(l).ok())
        .collect()
}

/// One search hit: the record and its match score.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub record: IndexRecord,
    /// Distinct query tokens the record shares (tool + input +
    /// output), the `memory.rs` overlap score.
    pub score: usize,
    /// A bounded window of the output around the first match
    /// (or its head when the match is in the tool/input only).
    pub excerpt: String,
}

/// Search an already-loaded index. Score = distinct shared
/// tokens between the query and the record's tool + input +
/// output; zero-overlap records never return. Ties break toward
/// the newer record — the latest run of a command is usually
/// the one that matters.
pub fn search_records(records: &[IndexRecord], query: &str, limit: usize) -> Vec<SearchHit> {
    let query_tokens = crate::memory::tokenize(query);
    if query_tokens.is_empty() {
        return Vec::new();
    }
    let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
    let mut hits: Vec<(usize, usize, SearchHit)> = Vec::new(); // (score, position, hit)
    for (pos, rec) in records.iter().enumerate() {
        let haystack = format!("{} {} {}", rec.tool, rec.input, rec.output);
        let hay_tokens = crate::memory::tokenize(&haystack);
        let score = query_tokens.intersection(&hay_tokens).count();
        if score == 0 {
            continue;
        }
        hits.push((
            score,
            pos,
            SearchHit {
                record: rec.clone(),
                score,
                excerpt: excerpt_for(&rec.output, query),
            },
        ));
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    hits.truncate(limit);
    hits.into_iter().map(|(_, _, h)| h).collect()
}

/// Search an index file by path (loads, then [`search_records`]).
pub fn search(path: &Path, query: &str, limit: usize) -> Vec<SearchHit> {
    search_records(&load(path), query, limit)
}

/// A bounded excerpt of `output` around the first whole-word or
/// substring occurrence of any query term; the head of the
/// output when no term appears in it literally (the match may
/// have been in the tool name or the input).
fn excerpt_for(output: &str, query: &str) -> String {
    let lower = output.to_lowercase();
    let mut best: Option<usize> = None;
    for term in query
        .split(|c: char| !c.is_alphanumeric())
        .map(|t| t.to_lowercase())
        .filter(|t| t.len() >= 2)
    {
        if let Some(pos) = lower.find(&term) {
            best = Some(match best {
                Some(b) => b.min(pos),
                None => pos,
            });
        }
    }
    let total = output.chars().count();
    if total <= EXCERPT_MAX_CHARS {
        return output.to_string();
    }
    // Work in char space so the window never splits a codepoint.
    let chars: Vec<char> = output.chars().collect();
    let byte_pos = best.unwrap_or(0);
    let char_pos = output[..byte_pos.min(output.len())].chars().count();
    let start = char_pos.saturating_sub(160);
    let end = (start + EXCERPT_MAX_CHARS).min(chars.len());
    let mut excerpt: String = chars[start..end].iter().collect();
    if start > 0 {
        excerpt = format!("…{excerpt}");
    }
    if end < chars.len() {
        excerpt.push('…');
    }
    excerpt
}

/// Execute a `search_outputs` tool call against the session's
/// index file.
pub fn execute(path: &Path, input: &Value) -> ToolOutput {
    let Some(query) = input.get("query").and_then(|q| q.as_str()) else {
        return ToolOutput::err("search_outputs needs a string `query`");
    };
    if query.trim().is_empty() {
        return ToolOutput::err("search_outputs needs a non-empty `query`");
    }
    let limit = input
        .get("limit")
        .and_then(|l| l.as_u64())
        .map(|l| l as usize)
        .unwrap_or(DEFAULT_SEARCH_LIMIT);
    let records = load(path);
    if records.is_empty() {
        return ToolOutput::ok(
            "(no tool outputs are indexed yet in this session — the index fills as tools run)",
        );
    }
    let hits = search_records(&records, query, limit);
    if hits.is_empty() {
        return ToolOutput::ok(format!(
            "no earlier tool output matches '{query}' ({} outputs indexed)",
            records.len()
        ));
    }
    let mut out = format!(
        "{} matching tool output(s) of {} indexed, best first:\n",
        hits.len(),
        records.len()
    );
    for hit in &hits {
        let rec = &hit.record;
        out.push_str(&format!(
            "\n--- {} {} · input: {}\n{}",
            rec.tool,
            if rec.is_error { "(error)" } else { "" },
            rec.input,
            hit.excerpt.trim_end()
        ));
    }
    ToolOutput::ok(tail_cap(&out, RESULT_MAX_CHARS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_session() -> PathBuf {
        std::env::temp_dir().join(format!("oah-tidx-{}.jsonl", uuid::Uuid::new_v4()))
    }

    #[test]
    fn path_sits_beside_the_session_file() {
        let p = path_for_session(Path::new("/tmp/sessions/run-42.jsonl"));
        assert_eq!(
            p,
            PathBuf::from("/tmp/sessions/run-42.jsonl.toolindex.jsonl")
        );
    }

    #[test]
    fn record_and_search_roundtrip() {
        let session = temp_session();
        let idx = path_for_session(&session);
        record(
            &idx,
            "bash",
            &json!({"command": "cargo test"}),
            "test parser::tests::lex ... ok\ntest result: ok. 42 passed",
            false,
        );
        record(
            &idx,
            "read",
            &json!({"path": "src/main.rs"}),
            "fn main() { println!(\"hello\"); }",
            false,
        );
        record(
            &idx,
            "bash",
            &json!({"command": "cargo build"}),
            "error[E0308]: mismatched types in lexer.rs",
            true,
        );

        let hits = search(&idx, "cargo test passed", 5);
        assert_eq!(hits.len(), 2, "both bash records share 'cargo'; the read does not");
        assert_eq!(hits[0].record.tool, "bash");
        assert_eq!(hits[0].score, 3, "the test run matches all three terms");
        assert!(hits[0].excerpt.contains("42 passed"), "{}", hits[0].excerpt);

        let hits = search(&idx, "lexer error", 5);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].record.is_error);
        assert!(hits[0].excerpt.contains("mismatched types"));

        // No overlap = no hits, and stopword-only queries are empty.
        assert!(search(&idx, "zebra xylophone", 5).is_empty());
        assert!(search(&idx, "the and of", 5).is_empty());
        std::fs::remove_file(&idx).ok();
    }

    #[test]
    fn newer_record_wins_a_tie() {
        let session = temp_session();
        let idx = path_for_session(&session);
        record(&idx, "bash", &json!({"command": "make"}), "build one done", false);
        record(&idx, "bash", &json!({"command": "make"}), "build two done", false);
        let hits = search(&idx, "build done", 5);
        assert_eq!(hits.len(), 2);
        assert!(
            hits[0].record.output.contains("two"),
            "the newer record ranks first: {}",
            hits[0].record.output
        );
        std::fs::remove_file(&idx).ok();
    }

    #[test]
    fn stored_output_is_capped_and_says_so() {
        let session = temp_session();
        let idx = path_for_session(&session);
        let big = "x".repeat(MAX_STORED_OUTPUT_CHARS + 5_000);
        record(&idx, "bash", &json!({"command": "yes"}), &big, false);
        let records = load(&idx);
        assert_eq!(records.len(), 1);
        assert!(
            records[0].output.chars().count() < MAX_STORED_OUTPUT_CHARS + 200,
            "stored output stays bounded, got {}",
            records[0].output.chars().count()
        );
        assert!(records[0].output.contains("index kept the first"));
        std::fs::remove_file(&idx).ok();
    }

    #[test]
    fn execute_reports_empty_index_and_bad_calls() {
        let idx = path_for_session(&temp_session());
        let out = execute(&idx, &json!({"query": "anything"}));
        assert!(!out.is_error && out.content.contains("no tool outputs"), "{}", out.content);
        assert!(execute(&idx, &json!({})).is_error);
        assert!(execute(&idx, &json!({"query": "  "})).is_error);

        record(&idx, "grep", &json!({"pattern": "needle"}), "found needle in haystack.rs", false);
        let out = execute(&idx, &json!({"query": "needle haystack"}));
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("grep"), "{}", out.content);
        assert!(out.content.contains("needle in haystack"), "{}", out.content);
        std::fs::remove_file(&idx).ok();
    }

    #[test]
    fn torn_last_line_is_skipped_not_fatal() {
        let session = temp_session();
        let idx = path_for_session(&session);
        record(&idx, "bash", &json!({"command": "ls"}), "one two three", false);
        // Simulate a killed run tearing the final append.
        let mut f = std::fs::OpenOptions::new().append(true).open(&idx).unwrap();
        writeln!(f, "{{\"ts\": 1, \"tool\": \"ba").unwrap();
        drop(f);
        let records = load(&idx);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tool, "bash");
        std::fs::remove_file(&idx).ok();
    }
}
