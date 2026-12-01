//! Memory store: episodic records of finished runs, persisted as JSONL
//! (one record per line) under the data dir, the same format as
//! sessions (`src/session.rs`). SQLite is explicitly future work —
//! see the design doc, `docs/plans/unified-loop-orchestrator.md` §9.
//!
//! Retrieval is **keyword/token-overlap only** — no embeddings, no new
//! dependencies. A record's score is the number of distinct query
//! tokens shared with its summary + files + failure signature,
//! boosted when the record's verdict is a failure (the Agent Graph
//! paper: "a documented failure is often more instructive than an
//! undocumented success") and by recency. Records with zero overlap
//! are never returned as hits.
//!
//! Paper provenance (Talluri, "The Agent Graph", 2026 —
//! `~/workspace/agent-graph-paper/final/paper.md`):
//! - A `MemoryRecord` is the paper's **Memory** node type: an episodic
//!   record of a finished run (summary, touch-areas/keywords as
//!   `files`, failure signature).
//! - Invariant 2 (derived memories): every Memory node must have a
//!   provenance `derived-from` edge to a Run node. This module stores
//!   the record; the graph side of that invariant lives in
//!   `crate::graph` — when a record is appended, the caller also adds
//!   a Memory node + `DerivedFrom` edge (see INTEGRATION.md).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

/// One episodic memory: a summary of a finished run, for recall
/// before planning a later, related task.
///
/// This is the paper's **Memory** node type (Definition 1, Table 1):
/// "Episodic record of a finished run — summary, touch-areas,
/// keywords".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryRecord {
    pub id: String,
    pub source_session: String,
    pub source_run: String,
    pub summary: String,
    /// The run's verdict, when one was recorded (e.g. "keep",
    /// "reject", "failed"). A failure verdict boosts retrieval:
    /// failures teach more.
    pub verdict: Option<String>,
    /// Files the run touched (the paper's touch-areas, recorded as
    /// paths). Also searched by `search`.
    pub files: Vec<String>,
    /// First-line failure signature of the run, when it failed
    /// (e.g. `check:acceptance:exit code 4` — the paper's
    /// failure-signature example). Also searched by `search`.
    pub failure_signature: Option<String>,
    /// Seconds since the Unix epoch, as in `session.rs` / `trace.rs`.
    pub created_at: f64,
}

impl MemoryRecord {
    pub fn new(
        source_session: impl Into<String>,
        source_run: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        MemoryRecord {
            id: uuid::Uuid::new_v4().to_string(),
            source_session: source_session.into(),
            source_run: source_run.into(),
            summary: summary.into(),
            verdict: None,
            files: Vec::new(),
            failure_signature: None,
            created_at: now_secs(),
        }
    }

    /// True when this memory records a failed/rejected run. A
    /// failure verdict *or* a recorded failure signature counts:
    /// either way the run is evidence about what not to repeat.
    pub fn is_failure(&self) -> bool {
        if self.failure_signature.is_some() {
            return true;
        }
        match &self.verdict {
            Some(v) => is_failure_verdict(v),
            None => false,
        }
    }
}

/// A memory with its retrieval score (see `MemoryStore::search`).
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredMemory {
    pub record: MemoryRecord,
    pub score: f64,
}

/// Words that carry no retrieval signal. Kept deliberately small:
/// only closed-class words are dropped, never domain words.
const STOPWORDS: &[&str] = &[
    "the", "a", "an", "and", "or", "to", "of", "in", "on", "for", "with", "is", "it", "this",
    "that", "from", "by", "as", "at", "be", "are", "was", "were", "i", "we", "you", "do",
    "does", "did", "not", "no",
];

/// Lowercase alphanumeric tokenisation, shared with `crate::graph`
/// so memory search and graph `memories_for` rank the same way.
pub(crate) fn tokenize(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(|t| t.to_lowercase())
        .filter(|t| t.len() >= 2 && !STOPWORDS.contains(&t.as_str()))
        .collect()
}

/// True when a verdict string names a failure: fail / reject / block
/// / error (case-insensitive substring match).
pub fn is_failure_verdict(verdict: &str) -> bool {
    let v = verdict.to_lowercase();
    v.contains("fail") || v.contains("reject") || v.contains("block") || v.contains("error")
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Default memory file: `<data dir>/oah/memory.jsonl`, mirroring
/// `session::sessions_dir()` (`<data dir>/oah/sessions`).
pub fn default_memory_path() -> Result<PathBuf> {
    let dir = dirs::data_dir()
        .ok_or_else(|| anyhow::anyhow!("no data directory"))?
        .join("oah");
    Ok(dir.join("memory.jsonl"))
}

/// JSONL-backed memory store. Records are held in memory and
/// appended to the file on `append`; the file is the durable store
/// (a crash loses a process, never a fact — paper §5).
pub struct MemoryStore {
    path: PathBuf,
    records: Vec<MemoryRecord>,
}

impl MemoryStore {
    /// Open the default store (`default_memory_path()`), loading any
    /// records already on disk. Creates parent directories.
    pub fn open() -> Result<Self> {
        Self::open_at(&default_memory_path()?)
    }

    /// Open the store at an explicit path (tests use a temp dir).
    /// Missing file = empty store; malformed lines are skipped, as
    /// in `session::load_messages`.
    pub fn open_at(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut records = Vec::new();
        if path.exists() {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading memory file {}", path.display()))?;
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(rec) = serde_json::from_str::<MemoryRecord>(line) {
                    records.push(rec);
                }
            }
        }
        Ok(MemoryStore {
            path: path.to_path_buf(),
            records,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// All records, in append order.
    pub fn all(&self) -> &[MemoryRecord] {
        &self.records
    }

    /// Append a record durably (JSONL line + in-memory vec). An
    /// empty id is replaced with a fresh UUID; a zero `created_at`
    /// is replaced with now.
    pub fn append(&mut self, mut record: MemoryRecord) -> Result<()> {
        if record.id.trim().is_empty() {
            record.id = uuid::Uuid::new_v4().to_string();
        }
        if record.created_at == 0.0 {
            record.created_at = now_secs();
        }
        let line = serde_json::to_string(&record)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("opening memory file {}", self.path.display()))?;
        writeln!(file, "{line}")?;
        file.flush()?;
        self.records.push(record);
        Ok(())
    }

    /// Keyword/token-overlap retrieval.
    ///
    /// Score = (distinct shared tokens between the query and the
    /// record's summary + files + failure signature) × 1.5 when the
    /// record is a failure, plus a recency bonus in (0, 0.5] — the
    /// newest record in the store gets 0.5, older ones decay as
    /// `0.5 / (1 + age_in_days)` relative to that newest record.
    /// Records with zero shared tokens are never returned (score
    /// must be > 0). Results are sorted by score desc, then
    /// `created_at` desc, then id asc (deterministic ties).
    pub fn search(&self, query: &str, limit: usize) -> Vec<ScoredMemory> {
        if limit == 0 {
            return Vec::new();
        }
        let query_tokens = tokenize(query);
        if query_tokens.is_empty() {
            return Vec::new();
        }
        // Recency is relative to the newest record in the store, so
        // scoring is deterministic and needs no clock.
        let newest = self
            .records
            .iter()
            .map(|r| r.created_at)
            .fold(0.0f64, f64::max);
        let mut scored: Vec<ScoredMemory> = self
            .records
            .iter()
            .filter_map(|rec| {
                let mut haystack = String::new();
                haystack.push_str(&rec.summary);
                for f in &rec.files {
                    haystack.push(' ');
                    haystack.push_str(f);
                }
                if let Some(sig) = &rec.failure_signature {
                    haystack.push(' ');
                    haystack.push_str(sig);
                }
                let hay = tokenize(&haystack);
                let overlap = query_tokens.intersection(&hay).count();
                if overlap == 0 {
                    return None; // zero-score records are never hits
                }
                let mut score = overlap as f64;
                if rec.is_failure() {
                    score *= 1.5; // failures teach more (paper §4)
                }
                let age_days = ((newest - rec.created_at) / 86_400.0).max(0.0);
                score += 0.5 / (1.0 + age_days);
                Some(ScoredMemory {
                    record: rec.clone(),
                    score,
                })
            })
            .collect();
        scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.record.created_at.partial_cmp(&a.record.created_at).unwrap_or(std::cmp::Ordering::Equal))
                .then(a.record.id.cmp(&b.record.id))
        });
        scored.truncate(limit);
        scored
    }

    /// The recall the planner calls before planning: the shortlist
    /// of prior memories relevant to `task`, most useful first.
    /// See the design doc §9 — the shortlist goes into context so
    /// the run can avoid repeating a documented failure.
    pub fn recall_for_task(&self, task: &str, limit: usize) -> Vec<ScoredMemory> {
        self.search(task, limit)
    }
}

/// Free-function form of `MemoryStore::recall_for_task`, for call
/// sites that hold a store by reference (see INTEGRATION.md).
pub fn recall_for_task(store: &MemoryStore, task: &str, limit: usize) -> Vec<ScoredMemory> {
    store.recall_for_task(task, limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store() -> (MemoryStore, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("oah-mem-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("memory.jsonl");
        (MemoryStore::open_at(&path).unwrap(), dir)
    }

    fn rec(id: &str, summary: &str, created_at: f64) -> MemoryRecord {
        MemoryRecord {
            id: id.into(),
            source_session: "s1".into(),
            source_run: "r1".into(),
            summary: summary.into(),
            verdict: None,
            files: vec![],
            failure_signature: None,
            created_at,
        }
    }

    #[test]
    fn append_and_reload_roundtrip() {
        let (mut store, dir) = tmp_store();
        let mut r = rec("m1", "fixed the revert test", 1_700_000_000.0);
        r.files = vec!["src/verify.rs".into()];
        store.append(r).unwrap();
        assert_eq!(store.all().len(), 1);
        let reloaded = MemoryStore::open_at(store.path()).unwrap();
        assert_eq!(reloaded.all().len(), 1);
        assert_eq!(reloaded.all()[0].id, "m1");
        assert_eq!(reloaded.all()[0].files, vec!["src/verify.rs"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn failure_boost_beats_equal_overlap_success() {
        let (mut store, dir) = tmp_store();
        // Same overlap (2 shared tokens: "revert", "test") for both.
        let mut ok = rec("ok", "revert test passed on first try", 1_700_000_000.0);
        ok.verdict = Some("keep".into());
        let mut bad = rec("bad", "revert test failed, helper import", 1_700_000_000.0);
        bad.verdict = Some("reject".into());
        store.append(ok).unwrap();
        store.append(bad).unwrap();
        let hits = store.search("revert test", 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].record.id, "bad", "failure must rank first");
        assert!(hits[0].score > hits[1].score);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn failure_signature_alone_counts_as_failure() {
        let (mut store, dir) = tmp_store();
        let mut sig = rec("sig", "acceptance check broke the build", 1_700_000_000.0);
        sig.failure_signature = Some("check:acceptance:exit code 4".into());
        let plain = rec("plain", "acceptance check passed cleanly", 1_700_000_000.0);
        store.append(sig).unwrap();
        store.append(plain).unwrap();
        let hits = store.search("acceptance check", 10);
        assert_eq!(hits[0].record.id, "sig");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recency_breaks_ties() {
        let (mut store, dir) = tmp_store();
        store.append(rec("old", "cargo test flaky network", 1_700_000_000.0)).unwrap();
        store
            .append(rec("new", "cargo test flaky network", 1_700_086_400.0))
            .unwrap();
        let hits = store.search("cargo test flaky", 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].record.id, "new", "newer record must rank first");
        assert!(hits[0].score > hits[1].score);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn zero_score_records_are_never_hits() {
        let (mut store, dir) = tmp_store();
        store.append(rec("m1", "revert test failed", 1_700_000_000.0)).unwrap();
        assert!(store.search("unrelated kubernetes deploy", 10).is_empty());
        assert!(store.search("", 10).is_empty());
        assert!(store.search("the and of", 10).is_empty(), "stopwords only = no tokens");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_matches_files_and_signature_and_limits() {
        let (mut store, dir) = tmp_store();
        let mut r = rec("m1", "something broke", 1_700_000_000.0);
        r.files = vec!["src/verify.rs".into()];
        r.failure_signature = Some("check:acceptance:exit code 4".into());
        store.append(r).unwrap();
        store.append(rec("m2", "verify module notes", 1_700_000_000.0)).unwrap();
        // "verify" matches m1 via its file path and m2 via its summary.
        let hits = store.search("verify", 1);
        assert_eq!(hits.len(), 1);
        let hits = store.search("acceptance exit code", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record.id, "m1");
        assert!(hits[0].score > 0.0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recall_for_task_is_search() {
        let (mut store, dir) = tmp_store();
        store.append(rec("m1", "revert test failed", 1_700_000_000.0)).unwrap();
        let via_method = store.recall_for_task("revert test", 5);
        let via_fn = recall_for_task(&store, "revert test", 5);
        assert_eq!(via_method, via_fn);
        assert_eq!(via_method.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }
}
