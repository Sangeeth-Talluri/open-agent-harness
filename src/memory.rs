//! Memory store: typed long-term records — episodic run records plus
//! decisions, constraints, intentions (prospective memory: what a
//! future run must still do, and by when), procedures and facts —
//! persisted as JSONL
//! (one record per line) under the data dir, the same format as
//! sessions (`src/session.rs`). SQLite is explicitly future work —
//! see the design doc, `docs/plans/unified-loop-orchestrator.md` §9.
//!
//! Retrieval is **hybrid and local** — no cloud embeddings, no new
//! dependencies, no service to run. Exact token overlap is the
//! base signal; TF-IDF cosine over the store and a hashed
//! character-trigram vector add the fuzzy signal, so
//! "deployment" can recall "deploying" and rare terms outweigh
//! common ones. Scores are boosted when the record's verdict is
//! a failure (the Agent Graph paper: "a documented failure is
//! often more instructive than an undocumented success"), by
//! procedure ratings, and by recency. This is lexical-vector
//! similarity, honestly — not semantic embedding search; a
//! provider-embedding backend could slot behind the same
//! interface later, but recall must never require one.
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
/// What kind of memory a record is. Episodic is the original run
/// record; the typed kinds separate what happened from what was
/// decided, what must hold, and what is still owed — recall treats
/// them differently (constraints and due intentions are standing
/// context, served whether or not they match the task text).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum MemoryKind {
    #[default]
    Episodic,
    Fact,
    Decision,
    Constraint,
    Intention,
    Procedure,
}

impl MemoryKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            MemoryKind::Episodic => "episodic",
            MemoryKind::Fact => "fact",
            MemoryKind::Decision => "decision",
            MemoryKind::Constraint => "constraint",
            MemoryKind::Intention => "intention",
            MemoryKind::Procedure => "procedure",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "episodic" => Some(Self::Episodic),
            "fact" => Some(Self::Fact),
            "decision" => Some(Self::Decision),
            "constraint" => Some(Self::Constraint),
            "intention" => Some(Self::Intention),
            "procedure" => Some(Self::Procedure),
            _ => None,
        }
    }
}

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
    /// Ids of earlier records this record corrects or replaces
    /// (the chief-of-staff wiki discipline, via the skill review:
    /// **write history, not the present** — a changed claim gets a
    /// new dated entry that supersedes the old one; the old entry
    /// is never edited). Superseded records stay in the store but
    /// are excluded from `search` recall, and `oah graph check`
    /// flags graph Memory nodes that still cite them.
    #[serde(default)]
    pub supersedes: Vec<String>,
    /// The commit this record's claim about code was true at,
    /// when the claim is about code (same discipline: claims
    /// about code cite the commit they were true at).
    #[serde(default)]
    pub commit_ref: Option<String>,
    /// Memory taxonomy. Records written before kinds existed
    /// deserialize as episodic — the store never needs migration.
    #[serde(default)]
    pub kind: MemoryKind,
    /// Classification labels (domain, task type, lifecycle — the
    /// writer's scheme). Searched like the summary.
    #[serde(default)]
    pub tags: Vec<String>,
    /// For intentions: when the owed thing comes due (epoch
    /// seconds). Due and overdue intentions join the standing
    /// brief; an intention is retired by superseding it.
    #[serde(default)]
    pub due_at: Option<f64>,
    /// Partition this memory belongs to (e.g. a project name).
    /// `None` and `"global"` mean it applies everywhere; a scoped
    /// recall serves global records plus its own scope's, never
    /// another scope's — one project's constraints must not steer
    /// another project's runs.
    #[serde(default)]
    pub scope: Option<String>,
    /// Deliberation record for decisions: why this was chosen.
    /// A decision without one is an unsupported claim about the
    /// past — `audit` flags it.
    #[serde(default)]
    pub rationale: Option<String>,
    /// Options considered and not chosen, for decisions.
    #[serde(default)]
    pub alternatives: Vec<String>,
    /// Ids of records this one rests on (a constraint derived
    /// from a decision, a decision based on a fact). Audit flags
    /// bases that are unknown or have been superseded.
    #[serde(default)]
    pub based_on: Vec<String>,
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
            supersedes: Vec::new(),
            commit_ref: None,
            kind: MemoryKind::Episodic,
            tags: Vec::new(),
            due_at: None,
            scope: None,
            rationale: None,
            alternatives: Vec::new(),
            based_on: Vec::new(),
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
    let dir = crate::paths::data_dir()
        .ok_or_else(|| anyhow::anyhow!("no data directory"))?
        .join("oah");
    Ok(dir.join("memory.jsonl"))
}

/// JSONL-backed memory store. Records are held in memory and
/// appended to the file on `append`; the file is the durable store
/// (a crash loses a process, never a fact — paper §5).
/// One rating of a procedure memory (1-5), append-only in a
/// sibling JSONL file: ratings accumulate as evidence about
/// whether a procedure actually works, they never edit the
/// procedure record itself.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryRating {
    pub memory_id: String,
    pub score: u8,
    #[serde(default)]
    pub note: Option<String>,
    pub created_at: f64,
}

pub struct MemoryStore {
    path: PathBuf,
    records: Vec<MemoryRecord>,
    ratings: Vec<MemoryRating>,
}

fn ratings_path(memory_path: &Path) -> PathBuf {
    let stem = memory_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "memory".to_string());
    memory_path.with_file_name(format!("{stem}.ratings.jsonl"))
}

fn load_ratings(path: &Path) -> Vec<MemoryRating> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<MemoryRating>(l).ok())
        .filter(|r| (1..=5).contains(&r.score))
        .collect()
}

/// Does a record apply inside `scope`? Global records (no scope,
/// or `"global"`) apply everywhere; a scoped record applies only
/// in its own scope. An unscoped recall (`None`) sees everything
/// — that is the operator's view, not a run's.
pub fn scope_applies(record_scope: Option<&str>, scope: Option<&str>) -> bool {
    match scope {
        None => true,
        Some(want) => match record_scope {
            None => true,
            Some(have) => have == "global" || have == want,
        },
    }
}

/// Light suffix stemming for the vector signals only (exact
/// overlap keeps raw tokens): deploying/deployed/deployments
/// should be near each other even when they are not equal.
fn stem(token: &str) -> String {
    let mut t = token.to_string();
    for suffix in ["ments", "ment", "ing", "edly", "ed", "es", "s"] {
        if t.len() > suffix.len() + 3 && t.ends_with(suffix) {
            t.truncate(t.len() - suffix.len());
            break;
        }
    }
    t
}

fn term_counts(text: &str) -> std::collections::HashMap<String, f64> {
    let mut counts = std::collections::HashMap::new();
    for token in tokenize(text) {
        *counts.entry(stem(&token)).or_insert(0.0) += 1.0;
    }
    counts
}

/// Hashed character-trigram vector (512 buckets, signed hashing
/// to reduce collision bias), L2-normalized by the cosine.
fn ngram_vector(text: &str) -> Vec<f64> {
    const DIM: usize = 512;
    let mut v = vec![0.0f64; DIM];
    let normalized: String = text
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    for word in normalized.split_whitespace() {
        let padded = format!("  {word} ");
        let chars: Vec<char> = padded.chars().collect();
        for w in chars.windows(3) {
            let gram: String = w.iter().collect();
            // FNV-1a: deterministic across runs and platforms.
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for b in gram.bytes() {
                hash ^= b as u64;
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            let idx = (hash % DIM as u64) as usize;
            v[idx] += if hash >> 63 == 0 { 1.0 } else { -1.0 };
        }
    }
    v
}

fn cosine_dense(a: &[f64], b: &[f64]) -> f64 {
    let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let nb: f64 = b.iter().map(|x| x * x).sum::<f64>().sqrt();
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        (dot / (na * nb)).clamp(-1.0, 1.0)
    }
}

fn record_text(rec: &MemoryRecord) -> String {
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
    haystack.push(' ');
    haystack.push_str(rec.kind.as_str());
    for t in &rec.tags {
        haystack.push(' ');
        haystack.push_str(t);
    }
    if let Some(r) = &rec.rationale {
        haystack.push(' ');
        haystack.push_str(r);
    }
    for a in &rec.alternatives {
        haystack.push(' ');
        haystack.push_str(a);
    }
    haystack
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
        let ratings = load_ratings(&ratings_path(path));
        Ok(MemoryStore {
            path: path.to_path_buf(),
            records,
            ratings,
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
        // Memory is recalled into future prompts and shared across
        // sessions: a credential that lands here leaks repeatedly.
        // Redact well-known secret shapes at write time, whoever
        // the writer is.
        record.summary = redact_secrets(&record.summary);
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
        self.search_scoped(query, limit, None)
    }

    /// Search inside one scope partition: global records plus
    /// that scope's own, never another scope's.
    pub fn search_scoped(
        &self,
        query: &str,
        limit: usize,
        scope: Option<&str>,
    ) -> Vec<ScoredMemory> {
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
        // Superseded records are history, not the present: a
        // correction replaced them, so recall must not serve the
        // stale claim. They remain in the store (and in `all()`).
        let superseded = self.superseded_ids();
        // Hybrid signals, computed once per search: document
        // frequencies over the active store for TF-IDF, and the
        // query's hashed trigram vector.
        let active: Vec<&MemoryRecord> = self
            .records
            .iter()
            .filter(|rec| !superseded.contains(&rec.id))
            .filter(|rec| scope_applies(rec.scope.as_deref(), scope))
            .collect();
        let mut doc_freq: std::collections::HashMap<String, f64> =
            std::collections::HashMap::new();
        for rec in &active {
            for term in term_counts(&record_text(rec)).keys() {
                *doc_freq.entry(term.clone()).or_insert(0.0) += 1.0;
            }
        }
        let n_docs = active.len().max(1) as f64;
        let idf = |term: &str| -> f64 {
            let df = doc_freq.get(term).copied().unwrap_or(0.0);
            ((n_docs + 1.0) / (df + 1.0)).ln() + 1.0
        };
        let query_terms = term_counts(query);
        let query_tfidf: std::collections::HashMap<String, f64> = query_terms
            .iter()
            .map(|(t, c)| (t.clone(), c * idf(t)))
            .collect();
        let query_norm: f64 = query_tfidf.values().map(|v| v * v).sum::<f64>().sqrt();
        let query_ngrams = ngram_vector(query);
        let mut scored: Vec<ScoredMemory> = self
            .records
            .iter()
            .filter(|rec| !superseded.contains(&rec.id))
            .filter(|rec| scope_applies(rec.scope.as_deref(), scope))
            .filter_map(|rec| {
                let haystack = record_text(rec);
                let hay = tokenize(&haystack);
                let overlap = query_tokens.intersection(&hay).count();
                // TF-IDF cosine (stemmed terms, rare terms weigh
                // more) and hashed-trigram cosine (morphology).
                let doc_terms = term_counts(&haystack);
                let (mut dot, mut doc_norm_sq) = (0.0f64, 0.0f64);
                for (term, count) in &doc_terms {
                    let w = count * idf(term);
                    doc_norm_sq += w * w;
                    if let Some(qw) = query_tfidf.get(term) {
                        dot += qw * w;
                    }
                }
                let tfidf_cos = if query_norm == 0.0 || doc_norm_sq == 0.0 {
                    0.0
                } else {
                    (dot / (query_norm * doc_norm_sq.sqrt())).clamp(0.0, 1.0)
                };
                let ngram_cos = cosine_dense(&query_ngrams, &ngram_vector(&haystack));
                // Exact overlap is the base; a record with none can
                // still be a hit on strong fuzzy evidence alone,
                // but scores below any exact match.
                if overlap == 0 && ngram_cos < 0.30 && tfidf_cos < 0.30 {
                    return None;
                }
                let mut score = if overlap > 0 {
                    overlap as f64 + 1.5 * tfidf_cos + 0.5 * ngram_cos.max(0.0)
                } else {
                    0.9 * tfidf_cos.max(ngram_cos)
                };
                if rec.is_failure() {
                    score *= 1.5; // failures teach more (paper §4)
                }
                // Procedure ratings are evidence a how-to works:
                // a 5-star procedure ranks above an unrated twin, a
                // 1-star below it. Bounded so ratings order equals,
                // never override relevance.
                if rec.kind == MemoryKind::Procedure {
                    if let Some((avg, _)) = self.rating_for(&rec.id) {
                        score *= 1.0 + (avg - 3.0) * 0.15;
                    }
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

    /// Recall inside one scope partition (see `search_scoped`).
    pub fn recall_for_task_scoped(
        &self,
        task: &str,
        limit: usize,
        scope: Option<&str>,
    ) -> Vec<ScoredMemory> {
        self.search_scoped(task, limit, scope)
    }

    /// Rate a procedure memory 1-5. Append-only evidence; the
    /// record itself is never edited. Refuses unknown ids,
    /// non-procedures and out-of-range scores — a rating that
    /// cannot be trusted must not enter ranking.
    pub fn rate(&mut self, memory_id: &str, score: u8, note: Option<&str>) -> Result<MemoryRating> {
        if !(1..=5).contains(&score) {
            anyhow::bail!("rating score must be 1-5, got {score}");
        }
        let Some(rec) = self.records.iter().find(|r| r.id == memory_id) else {
            anyhow::bail!("no memory with id '{memory_id}'");
        };
        if rec.kind != MemoryKind::Procedure {
            anyhow::bail!(
                "memory '{memory_id}' is a {}, only procedures are rated",
                rec.kind.as_str()
            );
        }
        let rating = MemoryRating {
            memory_id: memory_id.to_string(),
            score,
            note: note.map(|n| redact_secrets(n)),
            created_at: now_secs(),
        };
        let path = ratings_path(&self.path);
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("opening ratings file {}", path.display()))?;
        writeln!(file, "{}", serde_json::to_string(&rating)?)?;
        file.flush()?;
        self.ratings.push(rating.clone());
        Ok(rating)
    }

    /// Average rating and count for one memory, if rated.
    pub fn rating_for(&self, memory_id: &str) -> Option<(f64, usize)> {
        let scores: Vec<u8> = self
            .ratings
            .iter()
            .filter(|r| r.memory_id == memory_id)
            .map(|r| r.score)
            .collect();
        if scores.is_empty() {
            None
        } else {
            Some((
                scores.iter().map(|s| *s as f64).sum::<f64>() / scores.len() as f64,
                scores.len(),
            ))
        }
    }

    /// Every record id that some record in the store supersedes.
    pub fn superseded_ids(&self) -> std::collections::HashSet<String> {
        self.records
            .iter()
            .flat_map(|r| r.supersedes.iter().cloned())
            .collect()
    }

    /// Search restricted to one kind (e.g. only decisions).
    pub fn search_kind(&self, query: &str, kind: MemoryKind, limit: usize) -> Vec<ScoredMemory> {
        self.search(query, usize::MAX)
            .into_iter()
            .filter(|h| h.record.kind == kind)
            .take(limit)
            .collect()
    }

    /// Active (non-superseded) records of one kind, newest first.
    pub fn active_of_kind(&self, kind: MemoryKind) -> Vec<&MemoryRecord> {
        let superseded = self.superseded_ids();
        let mut out: Vec<&MemoryRecord> = self
            .records
            .iter()
            .filter(|r| r.kind == kind && !superseded.contains(&r.id))
            .collect();
        out.sort_by(|a, b| b.created_at.partial_cmp(&a.created_at).unwrap_or(std::cmp::Ordering::Equal));
        out
    }

    /// Standing context for a run, independent of the task text:
    /// every active constraint, plus intentions due within
    /// `horizon_days` or already overdue. Constraints are rules a
    /// run must not violate even when the task never mentions
    /// them; due intentions are prospective memory — the future
    /// arriving. Capped so standing context cannot crowd out the
    /// task itself.
    pub fn standing_brief(&self, now: f64, horizon_days: f64, cap: usize) -> Vec<&MemoryRecord> {
        self.standing_brief_scoped(now, horizon_days, cap, None)
    }

    /// Standing brief inside one scope partition.
    pub fn standing_brief_scoped(
        &self,
        now: f64,
        horizon_days: f64,
        cap: usize,
        scope: Option<&str>,
    ) -> Vec<&MemoryRecord> {
        let mut out: Vec<&MemoryRecord> = self
            .active_of_kind(MemoryKind::Constraint)
            .into_iter()
            .filter(|r| scope_applies(r.scope.as_deref(), scope))
            .collect();
        let horizon = now + horizon_days * 86_400.0;
        let mut due: Vec<&MemoryRecord> = self
            .active_of_kind(MemoryKind::Intention)
            .into_iter()
            .filter(|r| scope_applies(r.scope.as_deref(), scope))
            .filter(|r| r.due_at.map(|d| d <= horizon).unwrap_or(false))
            .collect();
        due.sort_by(|a, b| a.due_at.partial_cmp(&b.due_at).unwrap_or(std::cmp::Ordering::Equal));
        out.extend(due);
        out.truncate(cap);
        out
    }

    /// Store hygiene findings (the write-history discipline):
    /// a `supersedes` link pointing at a record that does not
    /// exist is a dangling correction — the stale claim it meant
    /// to replace is still being served as current.
    pub fn audit(&self) -> Vec<String> {
        self.audit_at(now_secs())
    }

    /// Deliberation audit at a point in time: is the reasoning
    /// behind standing memory still supported? Flags dangling
    /// corrections, active decisions with no recorded rationale,
    /// records resting on unknown or superseded bases, overdue
    /// intentions still standing, and procedures that keep
    /// rating poorly yet keep being recalled. Findings are
    /// advisory — audit never edits or deletes.
    pub fn audit_at(&self, now: f64) -> Vec<String> {
        let ids: std::collections::HashSet<&str> =
            self.records.iter().map(|r| r.id.as_str()).collect();
        let superseded = self.superseded_ids();
        let mut out = Vec::new();
        for r in &self.records {
            for target in &r.supersedes {
                if !ids.contains(target.as_str()) {
                    out.push(format!(
                        "memory '{}' supersedes unknown record '{target}': the correction dangles — the record it meant to replace may still be served as current",
                        r.id
                    ));
                }
            }
            if superseded.contains(&r.id) {
                continue; // history, not standing claims
            }
            if r.kind == MemoryKind::Decision
                && r.rationale.as_deref().map(|t| t.trim().is_empty()).unwrap_or(true)
            {
                out.push(format!(
                    "decision '{}' ({}) has no recorded rationale: future runs cannot tell why it was chosen or when it stops applying",
                    r.id, r.summary
                ));
            }
            for base in &r.based_on {
                if !ids.contains(base.as_str()) {
                    out.push(format!(
                        "memory '{}' is based on unknown record '{base}': its support cannot be checked",
                        r.id
                    ));
                } else if superseded.contains(base) {
                    out.push(format!(
                        "memory '{}' is based on superseded record '{base}': the basis was replaced, so this record needs re-examination",
                        r.id
                    ));
                }
            }
            if r.kind == MemoryKind::Intention {
                if let Some(due) = r.due_at {
                    if due < now {
                        out.push(format!(
                            "intention '{}' ({}) is overdue and still standing: do it, reschedule it, or supersede it",
                            r.id, r.summary
                        ));
                    }
                }
            }
            if r.kind == MemoryKind::Procedure {
                if let Some((avg, count)) = self.rating_for(&r.id) {
                    if count >= 2 && avg <= 2.0 {
                        out.push(format!(
                            "procedure '{}' ({}) averages {avg:.1}/5 over {count} ratings and is still recalled: fix it or supersede it",
                            r.id, r.summary
                        ));
                    }
                }
            }
        }
        out
    }

    /// Consolidation report at the current time (see
    /// `consolidation_report_at`).
    pub fn consolidation_report(&self, stale_days: u64) -> ConsolidationReport {
        self.consolidation_report_at(now_secs(), stale_days)
    }

    /// Two-tier view of the store plus what periodic consolidation
    /// would look at, as an **advisory, read-only report** — it
    /// never edits, archives, or deletes a record. The hot tier is
    /// the active records recall serves; the cold tier is the
    /// superseded records kept as history. Pending work is:
    /// raw captures still tagged `inbox` (awaiting promotion into
    /// a typed record or retirement by superseding), active
    /// records whose summaries duplicate each other once case,
    /// punctuation, and whitespace are normalized away, and active
    /// episodic records older than `stale_days` (candidates to
    /// distill into a fact/procedure or retire). Superseded
    /// records are already cold, so they never count as pending.
    /// When nothing is pending the caller can fast-exit:
    /// consolidation has nothing to do.
    pub fn consolidation_report_at(&self, now: f64, stale_days: u64) -> ConsolidationReport {
        let superseded = self.superseded_ids();
        let active: Vec<&MemoryRecord> = self
            .records
            .iter()
            .filter(|r| !superseded.contains(&r.id))
            .collect();
        let cold = self.records.len() - active.len();

        let mut pending_inbox: Vec<&MemoryRecord> = active
            .iter()
            .copied()
            .filter(|r| {
                r.tags
                    .iter()
                    .any(|t| t.trim().eq_ignore_ascii_case(INBOX_TAG))
            })
            .collect();
        pending_inbox.sort_by(|a, b| {
            a.created_at
                .partial_cmp(&b.created_at)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.id.cmp(&b.id))
        });

        // Normalized-exact duplicates among active summaries.
        // Deliberately exact after normalization, not fuzzy: a
        // near-duplicate judgement is the operator's (or a future
        // model's), and this report must not guess two different
        // claims are one.
        let mut by_summary: std::collections::BTreeMap<String, Vec<&MemoryRecord>> =
            std::collections::BTreeMap::new();
        for rec in &active {
            let key = normalize_summary(&rec.summary);
            if !key.is_empty() {
                by_summary.entry(key).or_default().push(rec);
            }
        }
        let duplicate_groups: Vec<DuplicateGroup> = by_summary
            .into_iter()
            .filter(|(_, recs)| recs.len() > 1)
            .map(|(summary, mut recs)| {
                recs.sort_by(|a, b| {
                    a.created_at
                        .partial_cmp(&b.created_at)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then(a.id.cmp(&b.id))
                });
                DuplicateGroup {
                    summary,
                    ids: recs.iter().map(|r| r.id.clone()).collect(),
                }
            })
            .collect();

        let stale_before = now - stale_days as f64 * 86_400.0;
        let mut stale: Vec<&MemoryRecord> = active
            .iter()
            .copied()
            .filter(|r| r.kind == MemoryKind::Episodic && r.created_at < stale_before)
            .collect();
        stale.sort_by(|a, b| {
            a.created_at
                .partial_cmp(&b.created_at)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.id.cmp(&b.id))
        });

        let pending_inbox: Vec<String> = pending_inbox.iter().map(|r| r.id.clone()).collect();
        let stale_episodic: Vec<String> = stale.iter().map(|r| r.id.clone()).collect();
        let nothing_pending =
            pending_inbox.is_empty() && duplicate_groups.is_empty() && stale_episodic.is_empty();
        ConsolidationReport {
            total: self.records.len(),
            active: active.len(),
            superseded_cold: cold,
            stale_days,
            pending_inbox,
            duplicate_groups,
            stale_episodic,
            nothing_pending,
            advisory_only: true,
        }
    }
}

/// Tag marking a raw capture that has not been consolidated yet:
/// an observation dropped in the inbox, awaiting promotion into a
/// typed record (fact, decision, procedure, …) or retirement by a
/// record that supersedes it. Active `inbox` records are the
/// pending queue `consolidation_report_at` surfaces.
pub const INBOX_TAG: &str = "inbox";

/// One set of active records sharing a normalized summary.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DuplicateGroup {
    /// The normalized summary the records share.
    pub summary: String,
    /// The duplicate record ids, oldest first.
    pub ids: Vec<String>,
}

/// The read-only consolidation report (see
/// `MemoryStore::consolidation_report_at`). Serializable so
/// `oah memory consolidate --json` can hand it to a scheduler or
/// a script unchanged.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ConsolidationReport {
    pub total: usize,
    /// Hot tier: active records recall serves.
    pub active: usize,
    /// Cold tier: superseded records kept as history.
    pub superseded_cold: usize,
    /// Age threshold (days) the stale-episodic list used.
    pub stale_days: u64,
    /// Active records still tagged `inbox`, oldest first.
    pub pending_inbox: Vec<String>,
    pub duplicate_groups: Vec<DuplicateGroup>,
    /// Active episodic records older than `stale_days`, oldest
    /// first.
    pub stale_episodic: Vec<String>,
    /// True when there is no pending consolidation work at all.
    pub nothing_pending: bool,
    /// Always true: consolidation reports, it never edits or
    /// deletes. Acting on it means appending a record that
    /// supersedes — write history, do not rewrite it.
    pub advisory_only: bool,
}

/// Normalize a summary for duplicate detection: lowercase, every
/// run of non-alphanumeric characters becomes one space, trimmed.
/// "Deploy:  STAGING!" and "deploy staging" are the same claim
/// recorded twice; anything subtler is left to a human judgement.
fn normalize_summary(summary: &str) -> String {
    let mut out = String::with_capacity(summary.len());
    let mut last_was_space = true; // trims the leading edge too
    for c in summary.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
            last_was_space = false;
        } else if !last_was_space {
            out.push(' ');
            last_was_space = true;
        }
    }
    out.trim_end().to_string()
}

/// Free-function form of `MemoryStore::recall_for_task`, for call
/// sites that hold a store by reference (see INTEGRATION.md).
pub fn recall_for_task(store: &MemoryStore, task: &str, limit: usize) -> Vec<ScoredMemory> {
    store.recall_for_task(task, limit)
}

/// The marker that replaces a redacted secret value. The key
/// name (and, for URLs, the user and host) stays visible so the
/// text remains readable; only the value is gone.
pub const REDACTED_SECRET: &str = "[redacted-secret]";

/// Split a config key into lowercase word components on `_`, `-`,
/// `.`, and camelCase transitions: `AWS_SECRET_ACCESS_KEY` →
/// `[aws, secret, access, key]`, `clientSecret` →
/// `[client, secret]`, `secretary` → `[secretary]`.
fn key_components(key: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in key.chars() {
        if c == '_' || c == '-' || c == '.' {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
        } else if c.is_ascii_uppercase() && prev_lower {
            out.push(std::mem::take(&mut cur));
            cur.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else {
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
            cur.push(c.to_ascii_lowercase());
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Is this key name one whose assigned value is a secret? The
/// secret word must be a whole component in the deciding
/// position — the last component (`DB_PASSWORD`, `access_token`,
/// `clientSecret`), a known `*_key` pair (`api_key`,
/// `AWS_SECRET_ACCESS_KEY`, `private_key`), or either of those
/// with a trailing `hash`/`value` (`password_hash`). That is
/// what keeps `token_count`, `password_policy`, `secretary`, and
/// `tokenizer` out: their secret-looking word is not the thing
/// being assigned.
fn is_secret_key(key: &str) -> bool {
    let comps = key_components(key);
    let comps: &[String] = match comps.last().map(|s| s.as_str()) {
        Some("hash") | Some("value") if comps.len() > 1 => &comps[..comps.len() - 1],
        _ => &comps,
    };
    let Some(last) = comps.last().map(|s| s.as_str()) else {
        return false;
    };
    if matches!(
        last,
        "password"
            | "passwd"
            | "passphrase"
            | "pwd"
            | "secret"
            | "token"
            | "apikey"
            | "credential"
            | "credentials"
            | "authorization"
    ) {
        return true;
    }
    if last == "key" && comps.len() >= 2 {
        return matches!(
            comps[comps.len() - 2].as_str(),
            "api" | "access" | "private" | "secret" | "encryption" | "signing" | "auth"
        );
    }
    false
}

/// Values that are obviously not a live secret: placeholders,
/// examples, references to where the secret lives (`${VAR}`,
/// `$VAR`, `<...>`, `{{...}}`), and status words. Redacting
/// these would only destroy information.
fn is_placeholder_value(value: &str) -> bool {
    let v = value.trim();
    let lower = v.to_ascii_lowercase();
    if v.is_empty()
        || v.starts_with('<')
        || v.starts_with("${")
        || v.starts_with("{{")
        || (v.starts_with('$')
            && v[1..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_'))
        || v.chars()
            .all(|c| c == 'x' || c == 'X' || c == '*' || c == '.')
    {
        return true;
    }
    const PLACEHOLDERS: &[&str] = &[
        "example",
        "changeme",
        "change-me",
        "change_me",
        "placeholder",
        "redacted",
        "[redacted",
        "your-",
        "your_",
        "insert",
        "sample",
        "dummy",
        "todo",
        "tbd",
        "null",
        "none",
        "true",
        "false",
        "n/a",
        "required",
        "optional",
        "enabled",
        "disabled",
        "provided",
        "missing",
        "invalid",
        "expired",
        "pass",
        "password",
    ];
    PLACEHOLDERS.iter().any(|p| lower.starts_with(p))
}

/// Should an assigned value be redacted? `colon_form` is the
/// weaker `key: value` shape, which also appears in prose
/// ("token: authentication failed"), so there the value must
/// also look secret-shaped — a digit, a symbol, mixed case, or
/// long — unless the key is a password key, where a plain long
/// word is exactly what a password looks like. The `=` and
/// quoted forms are assignment shapes, not prose, and need only
/// length and a non-placeholder value. Short values are never
/// redacted: below eight characters the false-positive cost
/// beats the leak.
fn assignment_value_is_secret(key: &str, value: &str, colon_form: bool) -> bool {
    let v = value.trim();
    if v.chars().count() < 8 || is_placeholder_value(v) {
        return false;
    }
    // A time or date (`token: 12:30:45`) is not a secret.
    if v.chars()
        .all(|c| c.is_ascii_digit() || c == ':' || c == '.' || c == '-')
    {
        return false;
    }
    if !colon_form {
        return true;
    }
    let comps = key_components(key);
    if matches!(
        comps.last().map(|s| s.as_str()),
        Some("password") | Some("passwd") | Some("passphrase") | Some("pwd")
    ) {
        return true;
    }
    v.chars().count() >= 16
        || v.chars().any(|c| c.is_ascii_digit())
        || v.chars().any(|c| !c.is_ascii_alphanumeric())
        || (v.chars().any(|c| c.is_ascii_lowercase()) && v.chars().any(|c| c.is_ascii_uppercase()))
}

/// Redact well-known credential shapes from text the harness
/// forwards — memory writes, error messages, summaries, and
/// tool output on its way to the model, the session file, trace
/// spans, lifecycle events, and the tool-output index. Covers
/// cloud access keys, private-key blocks, bearer tokens, common
/// API-key prefixes, JWTs, `Authorization:` header values,
/// passwords embedded in URLs (user and host stay visible), and
/// values assigned to secret-named keys in `KEY=value`,
/// `KEY: value`, JSON `"key": "value"`, and `--flag value`
/// forms (the key name stays visible). Deliberately narrow —
/// shapes with near-zero false positives, never prose: a bare
/// mention of the word "token", a short value, and placeholders
/// like `example`/`changeme`/`<redacted>` are left alone. This
/// only changes what the harness forwards; files on disk are
/// untouched.
pub fn redact_secrets(text: &str) -> String {
    use std::sync::OnceLock;
    // Whole-match shapes: the entire match is the secret.
    static WHOLE: OnceLock<Vec<regex::Regex>> = OnceLock::new();
    let whole = WHOLE.get_or_init(|| {
        [
            r"AKIA[0-9A-Z]{16}",
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
            r"(?i)bearer\s+[A-Za-z0-9._~+/=-]{16,}",
            r"\b(?:sk|ghp|gho|github_pat|xox[baprs])[-_][A-Za-z0-9._-]{16,}",
            // JWT: three base64url segments, header starting eyJ.
            r"\beyJ[A-Za-z0-9_-]{8,}={0,2}\.[A-Za-z0-9_-]{8,}={0,2}\.[A-Za-z0-9_-]{8,}={0,2}\b",
        ]
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .collect()
    });
    let mut out = text.to_string();
    for re in whole {
        out = re.replace_all(&out, REDACTED_SECRET).into_owned();
    }

    // Authorization header values (Basic/Digest/Token schemes and
    // bare long values). Bearer is already handled above; the
    // header name stays, the credential goes.
    static AUTH_HEADER: OnceLock<Vec<regex::Regex>> = OnceLock::new();
    let auth_header = AUTH_HEADER.get_or_init(|| {
        [
            r"(?i)(authorization\s*:\s*)(?:basic|digest|token)\s+[A-Za-z0-9._~+/=-]{8,}",
            r"(?im)^([ \t]*authorization\s*:\s*)[A-Za-z0-9._~+/=-]{16,}",
        ]
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .collect()
    });
    for re in auth_header {
        out = re
            .replace_all(&out, |caps: &regex::Captures| {
                format!("{}{}", &caps[1], REDACTED_SECRET)
            })
            .into_owned();
    }

    // Passwords embedded in URLs: scheme://user:pass@host keeps
    // the scheme, user, and host. A bare host:port has no `@`
    // and never matches.
    static URL_PASSWORD: OnceLock<regex::Regex> = OnceLock::new();
    let url_password = URL_PASSWORD.get_or_init(|| {
        regex::Regex::new(r"([a-zA-Z][a-zA-Z0-9+.-]*://[^/\s:@]+:)([^/\s@]+)(@)")
            .expect("static regex")
    });
    out = url_password
        .replace_all(&out, |caps: &regex::Captures| {
            let pass = &caps[2];
            if pass.chars().count() >= 4 && !is_placeholder_value(pass) {
                format!("{}{}{}", &caps[1], REDACTED_SECRET, &caps[3])
            } else {
                caps[0].to_string()
            }
        })
        .into_owned();

    // Values assigned to secret-named keys. The closure
    // validates the key name and the value shape, returning the
    // match unchanged otherwise, so only the value is replaced
    // and the key name stays visible. (Separate double- and
    // single-quote patterns: the regex crate has no
    // backreferences.)
    static QUOTED_KEY: OnceLock<Vec<regex::Regex>> = OnceLock::new();
    let quoted_key = QUOTED_KEY.get_or_init(|| {
        [
            r#"(?i)"([A-Za-z][A-Za-z0-9_.\-]{1,63})"(\s*[:=]\s*)"([^"\n]{1,512})""#,
            r"(?i)'([A-Za-z][A-Za-z0-9_.\-]{1,63})'(\s*[:=]\s*)'([^'\n]{1,512})'",
        ]
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .collect()
    });
    for re in quoted_key {
        out = re
            .replace_all(&out, |caps: &regex::Captures| {
                if is_secret_key(&caps[1])
                    && assignment_value_is_secret(&caps[1], &caps[3], false)
                {
                    let q = &caps[0][..1];
                    format!("{q}{}{q}{}{q}{}{q}", &caps[1], &caps[2], REDACTED_SECRET)
                } else {
                    caps[0].to_string()
                }
            })
            .into_owned();
    }

    static QUOTED_VALUE: OnceLock<Vec<regex::Regex>> = OnceLock::new();
    let quoted_value = QUOTED_VALUE.get_or_init(|| {
        [
            r#"(?i)\b([A-Za-z][A-Za-z0-9_.\-]{1,63})(\s*[:=]\s*)"([^"\n]{1,512})""#,
            r"(?i)\b([A-Za-z][A-Za-z0-9_.\-]{1,63})(\s*[:=]\s*)'([^'\n]{1,512})'",
        ]
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .collect()
    });
    for re in quoted_value {
        out = re
            .replace_all(&out, |caps: &regex::Captures| {
                if is_secret_key(&caps[1])
                    && assignment_value_is_secret(&caps[1], &caps[3], false)
                {
                    // The quote character sits right before the
                    // value in the match.
                    let q = &caps[0][caps[1].len() + caps[2].len()..][..1];
                    format!("{}{}{q}{}{q}", &caps[1], &caps[2], REDACTED_SECRET)
                } else {
                    caps[0].to_string()
                }
            })
            .into_owned();
    }

    static UNQUOTED: OnceLock<regex::Regex> = OnceLock::new();
    let unquoted = UNQUOTED.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)\b([A-Za-z][A-Za-z0-9_.\-]{1,63})(\s*[:=]\s*)([^\s,;"'\]}]{1,512})"#,
        )
        .expect("static regex")
    });
    out = unquoted
        .replace_all(&out, |caps: &regex::Captures| {
            // Trailing sentence punctuation is not part of the
            // value; keep it.
            let raw = &caps[3];
            let core = raw.trim_end_matches(['.', ')', ']', '!', '?']);
            let trailing = &raw[core.len()..];
            let colon_form = caps[2].contains(':');
            if is_secret_key(&caps[1]) && assignment_value_is_secret(&caps[1], core, colon_form) {
                format!("{}{}{}{}", &caps[1], &caps[2], REDACTED_SECRET, trailing)
            } else {
                caps[0].to_string()
            }
        })
        .into_owned();

    // `--api-key value` flag form: the dashes make it an
    // assignment shape even with a space separator.
    static FLAG: OnceLock<regex::Regex> = OnceLock::new();
    let flag = FLAG.get_or_init(|| {
        regex::Regex::new(r#"(?i)(--[A-Za-z][A-Za-z0-9\-]{1,63})(\s+)([^\s,;"']{1,512})"#)
            .expect("static regex")
    });
    out = flag
        .replace_all(&out, |caps: &regex::Captures| {
            let key = caps[1].trim_start_matches('-');
            let raw = &caps[3];
            let core = raw.trim_end_matches(['.', ')', ']', '!', '?']);
            let trailing = &raw[core.len()..];
            if is_secret_key(key) && assignment_value_is_secret(key, core, false) {
                format!("{}{}{}{}", &caps[1], &caps[2], REDACTED_SECRET, trailing)
            } else {
                caps[0].to_string()
            }
        })
        .into_owned();

    out
}

// ---------------------------------------------------------------------------
// The `remember` tool — the agent's memory WRITE path.
// ---------------------------------------------------------------------------

/// The registry name of the remember tool.
pub const REMEMBER_TOOL_NAME: &str = "remember";

/// The graph Run node remembered facts are derived from. The
/// remember tool is not itself a run; this stable, honestly
/// labelled node is its provenance anchor, so invariant 2 (every
/// Memory has a `derived-from` edge to a Run) holds for remembered
/// facts exactly as for run write-backs.
pub const REMEMBER_RUN_ID: &str = "run:remember-tool";

/// `remember`: store one fact in the memory store so future
/// sessions can recall it, and record it in the Agent Graph as a
/// Memory node with its provenance edge.
///
/// The tool goes through the registry's human-only gate review
/// exactly like every other tool — and is deliberately NOT
/// human-only: its gate subject is the tool name itself (the
/// `Tool` default), which matches no default human-only pattern,
/// and the fact's text is never part of the subject, so a fact
/// *about* a gated action (say, a note mentioning `git push`)
/// cannot trip the gate. A user who wants remembering gated can
/// add `remember` to their `human_only` list like any tool.
pub struct RememberTool {
    memory_path: PathBuf,
    graph_dir: PathBuf,
}

impl RememberTool {
    pub fn new(memory_path: PathBuf, graph_dir: PathBuf) -> Self {
        RememberTool {
            memory_path,
            graph_dir,
        }
    }

    /// The tool wired to the default memory store and graph dir.
    pub fn with_default_paths() -> Result<Self> {
        Ok(RememberTool::new(
            default_memory_path()?,
            crate::graph::default_dir()?,
        ))
    }

    /// Store the fact: append the memory record, then add the
    /// graph Memory node + provenance edge. The memory append is
    /// the durable write; a graph failure is reported in the tool
    /// result but does not lose the fact.
    fn store_fact(
        &self,
        fact: &str,
        supersedes: &[String],
        commit_ref: Option<&str>,
        kind: MemoryKind,
        tags: &[String],
        due_at: Option<f64>,
        scope: Option<&str>,
        rationale: Option<&str>,
        alternatives: &[String],
        based_on: &[String],
    ) -> std::result::Result<MemoryRecord, String> {
        let mut store = MemoryStore::open_at(&self.memory_path)
            .map_err(|e| format!("remember: could not open memory store: {e}"))?;
        let mut record = MemoryRecord::new("remember-tool", "remember-tool", fact);
        record.supersedes = supersedes.to_vec();
        record.commit_ref = commit_ref.map(|s| s.to_string());
        record.kind = kind;
        record.tags = tags.to_vec();
        record.due_at = due_at;
        record.scope = scope.map(|s| s.to_string());
        record.rationale = rationale.map(|s| s.to_string());
        record.alternatives = alternatives.to_vec();
        record.based_on = based_on.to_vec();
        store
            .append(record.clone())
            .map_err(|e| format!("remember: could not append memory: {e}"))?;
        // append() fills in the id when empty; re-read it from the
        // store's copy so the graph node uses the same id.
        record.id = store
            .all()
            .last()
            .map(|r| r.id.clone())
            .unwrap_or_else(|| record.id.clone());
        if let Ok(mut graph) = crate::graph::Graph::open_at(&self.graph_dir) {
            let _ = graph.add_node(crate::graph::Node::new(
                REMEMBER_RUN_ID,
                crate::graph::NodeType::Run,
                "remember tool (agent-stated facts)",
            ));
            let memory_id = format!("memory:{}", record.id);
            let _ = graph.add_node(
                crate::graph::Node::new(&memory_id, crate::graph::NodeType::Memory, fact)
                    .with_attrs(serde_json::json!({
                        "summary": fact,
                        "files": [],
                        "failure_signature": null,
                        "source": "remember-tool",
                        "supersedes": record.supersedes,
                        "commit_ref": record.commit_ref,
                        "kind": record.kind.as_str(),
                        "tags": record.tags,
                        "due_at": record.due_at,
                        "scope": record.scope,
                    })),
            );
            let _ = graph.add_edge(crate::graph::Edge::new(
                &memory_id,
                REMEMBER_RUN_ID,
                crate::graph::EdgeType::DerivedFrom,
            ));
        }
        Ok(record)
    }
}

#[async_trait::async_trait]
impl crate::tools::Tool for RememberTool {
    fn def(&self) -> crate::types::ToolDef {
        crate::types::ToolDef {
            name: REMEMBER_TOOL_NAME.to_string(),
            description: "Store one durable fact in long-term memory so future sessions can recall it (e.g. a project convention, a decision and its reason, a standing user preference). Use it sparingly, for facts that will matter again — not for transient run details, and not for an instruction given for the current run only: a one-off task order is a decision for that run, not a standing preference, and storing it as one would steer future runs wrongly. Set kind: decision (chosen, with reason), constraint (a rule future runs must not violate — recalled into every run), intention (something still owed, with due_in_days — resurfaces as it comes due), procedure (a reusable how-to), or fact. Never store credentials; secret-shaped text is redacted at write time.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "fact": {"type": "string", "description": "The fact to remember, as one self-contained statement."},
                    "supersedes": {"type": "array", "items": {"type": "string"}, "description": "Optional: ids of earlier memories this fact corrects or replaces. The old entries are kept as history but stop being recalled — write history, do not edit it."},
                    "commit": {"type": "string", "description": "Optional: the commit this claim about code is true at."},
                    "kind": {"type": "string", "enum": ["fact", "decision", "constraint", "intention", "procedure"], "description": "Optional: memory kind (default fact)."},
                    "tags": {"type": "array", "items": {"type": "string"}, "description": "Optional: classification labels, e.g. domain or task type."},
                    "due_in_days": {"type": "number", "description": "For intentions: days from now until it comes due."},
                    "scope": {"type": "string", "description": "Optional: partition this memory belongs to, e.g. the project name. Scoped memories are recalled only inside that scope; omit for global."},
                    "rationale": {"type": "string", "description": "For decisions: why this was chosen. A decision without a rationale is flagged by memory audit."},
                    "alternatives": {"type": "array", "items": {"type": "string"}, "description": "For decisions: options considered and not chosen."},
                    "based_on": {"type": "array", "items": {"type": "string"}, "description": "Optional: ids of memories this one rests on."}
                },
                "required": ["fact"]
            }),
        }
    }

    // No gate_subject override: the subject is the tool name
    // ("remember"), which matches no human-only pattern — see the
    // struct docs for why the fact text stays out of the subject.

    async fn run(
        &self,
        _ctx: &crate::tools::ToolContext,
        input: &serde_json::Value,
    ) -> crate::tools::ToolOutput {
        let fact = match input.get("fact").and_then(|v| v.as_str()) {
            Some(f) if !f.trim().is_empty() => f.trim(),
            _ => return crate::tools::ToolOutput::err("remember: missing or empty `fact`"),
        };
        let supersedes: Vec<String> = input
            .get("supersedes")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let commit = input.get("commit").and_then(|v| v.as_str());
        let kind = match input.get("kind").and_then(|v| v.as_str()) {
            None => MemoryKind::Fact,
            Some(k) => match MemoryKind::parse(k) {
                Some(parsed) if parsed != MemoryKind::Episodic => parsed,
                _ => {
                    return crate::tools::ToolOutput::err(format!(
                        "remember: unknown kind '{k}' (fact, decision, constraint, intention, procedure)"
                    ))
                }
            },
        };
        let tags: Vec<String> = input
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let due_at = input
            .get("due_in_days")
            .and_then(|v| v.as_f64())
            .map(|d| now_secs() + d * 86_400.0);
        let scope = input.get("scope").and_then(|v| v.as_str());
        let rationale = input.get("rationale").and_then(|v| v.as_str());
        let alternatives: Vec<String> = input
            .get("alternatives")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        let based_on: Vec<String> = input
            .get("based_on")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        match self.store_fact(
            fact,
            &supersedes,
            commit,
            kind,
            &tags,
            due_at,
            scope,
            rationale,
            &alternatives,
            &based_on,
        ) {
            Ok(record) => crate::tools::ToolOutput::ok(format!(
                "remembered [{}] (memory {}): {}",
                record.kind.as_str(),
                record.id,
                record.summary
            )),
            Err(e) => crate::tools::ToolOutput::err(e),
        }
    }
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
            supersedes: vec![],
            commit_ref: None,
            kind: MemoryKind::Episodic,
            tags: vec![],
            due_at: None,
            scope: None,
            rationale: None,
            alternatives: Vec::new(),
            based_on: Vec::new(),
            created_at,
        }
    }

    #[test]
    fn superseded_records_leave_recall_but_stay_in_history() {
        let (mut store, dir) = tmp_store();
        store.append(rec("m1", "the deploy target is staging", 1_700_000_000.0)).unwrap();
        let mut correction = rec("m2", "the deploy target is production", 1_700_100_000.0);
        correction.supersedes = vec!["m1".to_string()];
        correction.commit_ref = Some("abc1234".to_string());
        store.append(correction).unwrap();
        // History keeps both; recall serves only the correction.
        assert_eq!(store.all().len(), 2);
        let hits = store.search("deploy target", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record.id, "m2");
        assert!(store.audit().is_empty());
        // A dangling supersedes link is an audit finding.
        let mut dangling = rec("m3", "another fact", 1_700_200_000.0);
        dangling.supersedes = vec!["no-such-record".to_string()];
        store.append(dangling).unwrap();
        let audit = store.audit();
        assert_eq!(audit.len(), 1);
        assert!(audit[0].contains("dangles"), "{audit:?}");
        // Roundtrip: the new fields persist.
        let reloaded = MemoryStore::open_at(store.path()).unwrap();
        assert_eq!(reloaded.all()[1].supersedes, vec!["m1".to_string()]);
        assert_eq!(reloaded.all()[1].commit_ref.as_deref(), Some("abc1234"));
        std::fs::remove_dir_all(&dir).ok();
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

    #[tokio::test]
    async fn remember_tool_stores_fact_and_graph_node() {
        let dir = std::env::temp_dir().join(format!("oah-remember-{}", uuid::Uuid::new_v4()));
        let tool = RememberTool::new(dir.join("memory.jsonl"), dir.join("graph"));
        let ctx = crate::tools::ToolContext {
            cwd: dir.clone(),
            bash_timeout_secs: 5,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };
        let out = <RememberTool as crate::tools::Tool>::run(
            &tool,
            &ctx,
            &serde_json::json!({"fact": "the deploy freeze starts on Fridays"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        // The fact is in the memory store and recallable.
        let store = MemoryStore::open_at(&dir.join("memory.jsonl")).unwrap();
        assert_eq!(store.all().len(), 1);
        assert_eq!(store.all()[0].source_session, "remember-tool");
        assert_eq!(store.search("deploy freeze", 5).len(), 1);
        // The graph has the Memory node, its provenance Run node,
        // and the derived-from edge — invariant 2 holds for it.
        let graph = crate::graph::Graph::open_at(&dir.join("graph")).unwrap();
        let memory_id = format!("memory:{}", store.all()[0].id);
        assert!(graph.node(&memory_id).is_some());
        assert!(graph.node(REMEMBER_RUN_ID).is_some());
        assert!(graph
            .edges()
            .iter()
            .any(|e| e.from == memory_id && e.to == REMEMBER_RUN_ID));
        let violations = graph.verify_invariants();
        assert!(
            violations.iter().all(|v| !v.contains(&store.all()[0].id)),
            "{violations:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn remember_tool_is_not_human_only_gated() {
        use crate::tools::{DenyGate, ToolRegistry};
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("oah-remember-{}", uuid::Uuid::new_v4()));
        let mut registry = ToolRegistry::new(Arc::new(DenyGate));
        registry.register_external(Box::new(RememberTool::new(
            dir.join("memory.jsonl"),
            dir.join("graph"),
        )));
        let ctx = crate::tools::ToolContext {
            cwd: dir.clone(),
            bash_timeout_secs: 5,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };
        // Even a fact ABOUT a gated action must not trip the gate:
        // the subject is the tool name, never the fact text.
        let out = registry
            .execute(
                &ctx,
                "remember",
                &serde_json::json!({"fact": "never run git push without asking first"}),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("remembered"), "{}", out.content);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn remember_tool_states_the_decision_not_preference_rule() {
        use crate::tools::Tool;
        let dir = std::env::temp_dir().join(format!("oah-remember-{}", uuid::Uuid::new_v4()));
        let tool = RememberTool::new(dir.join("memory.jsonl"), dir.join("graph"));
        let description = tool.def().description;
        // The hygiene rule rides in the tool's own description:
        // a one-off task order is a decision for that run, never
        // a standing preference to store.
        assert!(
            description.contains("one-off task order is a decision for that run"),
            "{description}"
        );
        assert!(description.contains("standing user preference"), "{description}");
    }


    #[test]
    fn typed_memory_standing_brief_and_kind_search() {
        let (mut store, dir) = tmp_store();
        let now = 1_700_000_000.0;
        let mut c = rec("c1", "never deploy on Fridays", now);
        c.kind = MemoryKind::Constraint;
        store.append(c).unwrap();
        let mut due = rec("i1", "renew the signing certificate", now);
        due.kind = MemoryKind::Intention;
        due.due_at = Some(now + 2.0 * 86_400.0);
        store.append(due).unwrap();
        let mut far = rec("i2", "plan the offsite", now);
        far.kind = MemoryKind::Intention;
        far.due_at = Some(now + 90.0 * 86_400.0);
        store.append(far).unwrap();
        let mut d = rec("d1", "chose JWT for auth, stateless", now);
        d.kind = MemoryKind::Decision;
        d.tags = vec!["auth".into()];
        store.append(d).unwrap();
        // Standing brief: constraint + due intention, not the far one,
        // regardless of any task text.
        let brief: Vec<&str> = store.standing_brief(now, 7.0, 8).iter().map(|r| r.id.as_str()).collect();
        assert_eq!(brief, vec!["c1", "i1"]);
        // Superseding a constraint retires it from standing context.
        let mut lift = rec("c2", "Friday deploys allowed with approval", now + 10.0);
        lift.kind = MemoryKind::Constraint;
        lift.supersedes = vec!["c1".into()];
        store.append(lift).unwrap();
        let brief: Vec<&str> = store.standing_brief(now, 7.0, 8).iter().map(|r| r.id.as_str()).collect();
        assert_eq!(brief, vec!["c2", "i1"]);
        // Kind-filtered search and tag search.
        assert_eq!(store.search_kind("auth", MemoryKind::Decision, 5).len(), 1);
        assert!(store.search_kind("auth", MemoryKind::Constraint, 5).is_empty());
        // Pre-kind records deserialize as episodic.
        let old: MemoryRecord = serde_json::from_str(
            r#"{"id":"x","source_session":"s","source_run":"r","summary":"old","verdict":null,"files":[],"failure_signature":null,"created_at":1.0}"#,
        )
        .unwrap();
        assert_eq!(old.kind, MemoryKind::Episodic);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn secrets_are_redacted_at_write_time() {
        let (mut store, dir) = tmp_store();
        store
            .append(rec("s1", "key is AKIAIOSFODNN7EXAMPLE and Bearer abcdefghijklmnopqrstuvwxyz012345", 1_700_000_000.0))
            .unwrap();
        let stored = &store.all()[0].summary;
        assert!(!stored.contains("AKIA"), "{stored}");
        assert!(!stored.contains("abcdefghijklmnopqrstuvwxyz"), "{stored}");
        assert!(stored.contains("[redacted-secret]"), "{stored}");
        // Ordinary prose is untouched.
        assert_eq!(redact_secrets("the deploy target is staging"), "the deploy target is staging");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn redact_secrets_covers_assignments_jwt_url_and_auth_header() {
        // KEY=value: key stays visible, value goes. Namespaced
        // and camelCase secret keys count too.
        assert_eq!(
            redact_secrets("API_KEY=abcd1234efgh5678 done"),
            "API_KEY=[redacted-secret] done"
        );
        assert_eq!(
            redact_secrets("export AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLEKEY"),
            "export AWS_SECRET_ACCESS_KEY=[redacted-secret]"
        );
        assert_eq!(
            redact_secrets("clientSecret: abcdef123456"),
            "clientSecret: [redacted-secret]"
        );
        assert_eq!(
            redact_secrets("db_password = \"correct horse battery\""),
            "db_password = \"[redacted-secret]\""
        );
        // KEY: value (YAML / log form).
        assert_eq!(
            redact_secrets("access_token: abcdef1234567890"),
            "access_token: [redacted-secret]"
        );
        assert_eq!(
            redact_secrets("password: hunter2hunter2"),
            "password: [redacted-secret]"
        );
        // JSON form.
        assert_eq!(
            redact_secrets(r#"{"api_key": "abcd1234efgh5678", "region": "us-east-1"}"#),
            r#"{"api_key": "[redacted-secret]", "region": "us-east-1"}"#
        );
        assert_eq!(
            redact_secrets(r#"{"authorization": "Basic dXNlcjpwYXNzd29yZA=="}"#),
            r#"{"authorization": "[redacted-secret]"}"#
        );
        // Connection-string form: semicolon ends the value.
        assert_eq!(
            redact_secrets("Server=db;Password=abcd1234efgh;Database=app"),
            "Server=db;Password=[redacted-secret];Database=app"
        );
        // Flag form.
        assert_eq!(
            redact_secrets("deploy --api-key abcd1234efgh5678 --region us"),
            "deploy --api-key [redacted-secret] --region us"
        );
        // JWT.
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        assert_eq!(
            redact_secrets(&format!("session {jwt} ok")),
            "session [redacted-secret] ok"
        );
        // Password in a URL: user and host stay.
        assert_eq!(
            redact_secrets("postgres://app:s3cretpass@db.internal:5432/app"),
            "postgres://app:[redacted-secret]@db.internal:5432/app"
        );
        assert_eq!(
            redact_secrets("https://example.com:8080/health"),
            "https://example.com:8080/health"
        );
        // Authorization header values.
        assert_eq!(
            redact_secrets("Authorization: Basic dXNlcjpwYXNzd29yZA=="),
            "Authorization: [redacted-secret]"
        );
        assert_eq!(
            redact_secrets("curl -H 'Authorization: Bearer abcdef1234567890'"),
            "curl -H 'Authorization: [redacted-secret]'"
        );
    }

    #[test]
    fn redact_secrets_leaves_prose_short_and_placeholder_values() {
        for untouched in [
            // Bare mentions, no assignment.
            "the token expired and the secret rotation finished",
            "we discussed the password policy at length",
            // Prose after a colon is not an assignment.
            "token: authentication failed for this request",
            "password: required for this endpoint",
            // Short values.
            "password=abc123",
            "api_key: short",
            // Placeholders and references.
            "API_KEY=example123456789",
            "password=changeme123",
            "api_key=<redacted>",
            "token=${MY_TOKEN}",
            "secret=$MY_SECRET",
            "api_key: your-api-key-here",
            // Secret-looking words that are not the assigned thing.
            "token_count=123456789",
            "password_policy=minimum-length-12",
            "secretary_name=alexandra-smith",
            "tokenizer=model-bert-base",
            // Ordinary config.
            "region=us-east-1",
            "timeout: 30000",
            "{\"name\": \"a fairly long display name\"}",
            // Placeholder URL password.
            "postgres://app:password@localhost/app",
        ] {
            assert_eq!(redact_secrets(untouched), untouched, "{untouched}");
        }
    }

    #[test]
    fn procedure_ratings_order_equals_and_scopes_partition() {
        let (mut store, dir) = tmp_store();
        let now = 1_700_000_000.0;
        let mut good = rec("p-good", "deploy procedure run smoke checks", now);
        good.kind = MemoryKind::Procedure;
        store.append(good).unwrap();
        let mut bad = rec("p-bad", "deploy procedure skip smoke checks", now);
        bad.kind = MemoryKind::Procedure;
        store.append(bad).unwrap();
        store.rate("p-good", 5, Some("worked twice")).unwrap();
        store.rate("p-good", 5, None).unwrap();
        store.rate("p-bad", 1, None).unwrap();
        assert_eq!(store.rating_for("p-good"), Some((5.0, 2)));
        let hits = store.search("deploy procedure smoke", 5);
        assert_eq!(hits[0].record.id, "p-good");
        // Ratings persist across reopen and refuse nonsense.
        let mut reopened = MemoryStore::open_at(store.path()).unwrap();
        assert_eq!(reopened.rating_for("p-bad"), Some((1.0, 1)));
        assert!(reopened.rate("p-good", 9, None).is_err());
        assert!(reopened.rate("missing", 5, None).is_err());
        let mut fact = rec("f1", "a plain fact", now);
        fact.kind = MemoryKind::Fact;
        reopened.append(fact).unwrap();
        assert!(reopened.rate("f1", 5, None).is_err());
        // Scope partitioning: another project's constraint never
        // enters this scope's standing brief or recall; global does.
        let mut scoped = rec("c-scoped", "never deploy alpha on Fridays", now);
        scoped.kind = MemoryKind::Constraint;
        scoped.scope = Some("alpha".into());
        reopened.append(scoped).unwrap();
        let mut global = rec("c-global", "never deploy secrets in logs", now);
        global.kind = MemoryKind::Constraint;
        reopened.append(global).unwrap();
        let brief: Vec<&str> = reopened
            .standing_brief_scoped(now, 7.0, 8, Some("beta"))
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(brief, vec!["c-global"]);
        let brief: Vec<&str> = reopened
            .standing_brief_scoped(now, 7.0, 8, Some("alpha"))
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert!(brief.contains(&"c-scoped") && brief.contains(&"c-global"));
        assert!(reopened
            .search_scoped("deploy alpha", 5, Some("beta"))
            .iter()
            .all(|h| h.record.id != "c-scoped"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deliberation_audit_flags_unsupported_standing_memory() {
        let (mut store, dir) = tmp_store();
        let now = 1_700_000_000.0;
        let mut bare = rec("d-bare", "chose Postgres", now);
        bare.kind = MemoryKind::Decision;
        store.append(bare).unwrap();
        let mut sound = rec("d-sound", "chose JWT sessions", now);
        sound.kind = MemoryKind::Decision;
        sound.rationale = Some("stateless, no session store to run".into());
        sound.alternatives = vec!["server sessions".into()];
        store.append(sound).unwrap();
        let mut stale_basis = rec("c-stale", "tokens expire in an hour", now);
        stale_basis.kind = MemoryKind::Constraint;
        stale_basis.based_on = vec!["d-bare".into()];
        store.append(stale_basis).unwrap();
        let mut replace = rec("d-new", "chose SQLite", now + 10.0);
        replace.kind = MemoryKind::Decision;
        replace.rationale = Some("single node, simpler ops".into());
        replace.supersedes = vec!["d-bare".into()];
        store.append(replace).unwrap();
        let mut overdue = rec("i-late", "rotate keys", now);
        overdue.kind = MemoryKind::Intention;
        overdue.due_at = Some(now - 86_400.0);
        store.append(overdue).unwrap();
        let findings = store.audit_at(now);
        let text = findings.join("\n");
        assert!(text.contains("based on superseded record 'd-bare'"), "{text}");
        assert!(text.contains("intention 'i-late'"), "{text}");
        assert!(text.contains("overdue"), "{text}");
        // The superseded bare decision is history: no rationale
        // finding for it, and the sound decision is clean.
        assert!(!text.contains("decision 'd-bare'"), "{text}");
        assert!(!text.contains("d-sound"), "{text}");
        // Rationale text is searchable.
        assert_eq!(store.search("stateless session store", 5)[0].record.id, "d-sound");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn hybrid_recall_matches_morphology_without_exact_overlap() {
        let (mut store, dir) = tmp_store();
        let now = 1_700_000_000.0;
        store
            .append(rec("m1", "deploying the release rolled back safely", now))
            .unwrap();
        store
            .append(rec("m2", "gardening notes for spring planting", now))
            .unwrap();
        // "deployment" shares no exact token with m1; the fuzzy
        // signals must still recall it, and not the garden notes.
        let hits = store.search("deployment rollback", 5);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].record.id, "m1");
        // Exact matches still outrank fuzzy-only ones.
        store
            .append(rec("m3", "deployment rollback checklist", now))
            .unwrap();
        let hits = store.search("deployment rollback", 5);
        assert_eq!(hits[0].record.id, "m3");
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

    #[test]
    fn consolidation_report_tiers_inbox_duplicates_and_stale() {
        let (mut store, dir) = tmp_store();
        let now = 1_700_000_000.0;
        let day = 86_400.0;
        // Cold tier: superseded history, however old or inbox-y,
        // is never pending work.
        let mut old_inbox = rec("cold", "raw note from long ago", now - 400.0 * day);
        old_inbox.tags = vec!["inbox".into()];
        store.append(old_inbox).unwrap();
        let mut promoted = rec("promoted", "the raw note, distilled", now - day);
        promoted.kind = MemoryKind::Fact;
        promoted.supersedes = vec!["cold".into()];
        store.append(promoted).unwrap();
        // Pending inbox (tag match is case/space-insensitive).
        let mut inbox = rec("in1", "saw the cache stampede again", now - 2.0 * day);
        inbox.tags = vec![" Inbox ".into()];
        store.append(inbox).unwrap();
        // Normalized-exact duplicates: case/punctuation/whitespace
        // differences are the same claim recorded twice.
        store.append(rec("dup1", "Deploy target: STAGING!", now - 3.0 * day)).unwrap();
        store.append(rec("dup2", "deploy  target staging", now - 2.0 * day)).unwrap();
        store.append(rec("solo", "deploy target is production", now - day)).unwrap();
        // Stale episodic candidate; an equally old fact is not one
        // (typed records are standing knowledge, not run residue).
        store.append(rec("stale1", "ran the migration rehearsal", now - 91.0 * day)).unwrap();
        let mut old_fact = rec("fact1", "the API is versioned by path", now - 400.0 * day);
        old_fact.kind = MemoryKind::Fact;
        store.append(old_fact).unwrap();

        let before = std::fs::read_to_string(store.path()).unwrap();
        let report = store.consolidation_report_at(now, 90);
        assert_eq!(report.total, 8);
        assert_eq!(report.active, 7);
        assert_eq!(report.superseded_cold, 1);
        assert_eq!(report.pending_inbox, vec!["in1".to_string()]);
        assert_eq!(report.duplicate_groups.len(), 1);
        assert_eq!(report.duplicate_groups[0].summary, "deploy target staging");
        assert_eq!(
            report.duplicate_groups[0].ids,
            vec!["dup1".to_string(), "dup2".to_string()]
        );
        assert_eq!(report.stale_episodic, vec!["stale1".to_string()]);
        assert!(!report.nothing_pending);
        assert!(report.advisory_only);
        // Advisory means advisory: the store file is byte-identical.
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), before);
        assert_eq!(store.all().len(), 8);
        // The report serializes for --json consumers.
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["superseded_cold"], 1);
        assert_eq!(json["nothing_pending"], false);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn consolidation_nothing_pending_fast_exit_and_stale_boundary() {
        let (mut store, dir) = tmp_store();
        let now = 1_700_000_000.0;
        let day = 86_400.0;
        // Empty store: nothing pending.
        let report = store.consolidation_report_at(now, 90);
        assert_eq!(report.total, 0);
        assert!(report.nothing_pending);
        // Exactly at the threshold is not stale yet; a day past is.
        store.append(rec("edge", "boundary run", now - 90.0 * day)).unwrap();
        assert!(store.consolidation_report_at(now, 90).nothing_pending);
        store.append(rec("past", "older run", now - 91.0 * day)).unwrap();
        let report = store.consolidation_report_at(now, 90);
        assert_eq!(report.stale_episodic, vec!["past".to_string()]);
        assert!(!report.nothing_pending);
        // A wider threshold clears it again.
        assert!(store.consolidation_report_at(now, 365).nothing_pending);
        std::fs::remove_dir_all(&dir).ok();
    }
}
