//! Session persistence: JSONL files, one event per line, in the
//! spirit of pi's session format. A session can be resumed: the
//! messages are replayed into a new run.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::types::Message;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    SessionStart {
        session_id: String,
        provider: String,
        model: String,
        started_at: f64,
    },
    Message {
        message: Message,
    },
    Compaction {
        dropped_messages: usize,
        summary: String,
    },
    /// Checkpoint written before a compaction, so a compacted
    /// session can still answer "where were we?".
    Checkpoint {
        checkpoint: crate::orchestrator::Checkpoint,
    },
    /// The run switched models mid-flight (model routing: provider
    /// failures or a critic rejection moved the run to the fallback
    /// model). Recorded so a session shows which model produced
    /// what, and the switch is never silent.
    ModelSwitched {
        from_provider: String,
        from_model: String,
        to_provider: String,
        to_model: String,
        reason: String,
    },
    /// The model router (or a manual `/model` pin in chat) chose
    /// the model this run starts on. Recorded so a session shows
    /// WHY a model ran — class, pick, reason, and every candidate
    /// considered — not just that it ran.
    ModelSelected {
        decision: crate::router::ModelDecision,
    },
    Stop {
        reason: String,
    },
    /// A rewind happened: the conversation was truncated back to
    /// `keep_messages` messages and the checkpoint's files were
    /// restored. Recorded so a later resume replays the same
    /// truncated history instead of resurrecting rewound turns.
    Rewind {
        checkpoint_id: String,
        keep_messages: usize,
    },
    /// A step blocked on an out-of-band human action (an
    /// interactive sign-in — see `humanwait.rs`). The block
    /// carries the exact tool input, so a resume can retry the
    /// step verbatim once the human has acted. A wait with no
    /// later `HumanWaitResolved` is *pending*: resuming the
    /// session surfaces it before anything else runs (see
    /// [`pending_human_wait`]).
    HumanWait {
        block: crate::humanwait::HumanBlock,
    },
    /// The human answered a wait: `"done"` (the blocked step
    /// was retried), `"skipped"` (the run continued without
    /// it), or `"aborted"` (the human ended the run there).
    /// Closes the most recent `HumanWait`.
    HumanWaitResolved {
        resolution: String,
    },
    /// One model request's usage, recorded as it happens —
    /// including cached tokens, which the message events alone
    /// cannot reconstruct. Cost is `None` when the price is
    /// unknown, never $0-as-free. This is what lets a session
    /// file answer "what did this cost, and how much was cache?"
    /// without the trace export.
    Usage {
        provider: String,
        model: String,
        canonical_model: String,
        usage: crate::types::Usage,
        cost_usd: Option<f64>,
        latency_ms: f64,
        /// "executor" | "critic" | role name.
        kind: String,
    },
    /// One model request that FAILED, recorded as an error with
    /// a typed reason — never as a neutral completion, and
    /// never only as a stop string at the end of the run. This
    /// is what lets a session file answer "did requests fail,
    /// how many, and why?" (quota vs rate limit vs auth …)
    /// without re-reading prose. Build these with
    /// [`SessionEvent::request_error`], which classifies the
    /// message and redacts/truncates it before it lands on disk.
    RequestError {
        provider: String,
        model: String,
        canonical_model: String,
        error_type: RequestErrorType,
        /// Redacted and length-capped error message.
        message: String,
        /// "executor" | "critic" | "compaction" | role name.
        kind: String,
    },
}

/// Why a model request failed, as a small stable type set.
/// Serialized snake_case (`quota`, `rate_limit`, …) so session
/// files stay greppable and the names never drift with provider
/// wording. `Unknown` is an honest bucket, not a failure of the
/// classifier to try: an unrecognised error is recorded as
/// unknown rather than guessed into a type it may not be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestErrorType {
    /// The account's quota/billing allowance is exhausted.
    Quota,
    /// Too many requests in a window; retrying later may work.
    RateLimit,
    /// Credentials missing, invalid, or not permitted.
    Auth,
    /// The request did not fit the model's context window.
    ContextLength,
    /// The request never reliably reached the provider.
    Network,
    /// The provider itself errored (5xx, overloaded, upstream).
    Provider,
    /// A tool-side failure surfaced through the request path.
    Tool,
    /// None of the above matched; the message is still kept.
    Unknown,
}

impl RequestErrorType {
    /// Every type, in the fixed order summaries list them.
    pub const ALL: [RequestErrorType; 8] = [
        RequestErrorType::Quota,
        RequestErrorType::RateLimit,
        RequestErrorType::Auth,
        RequestErrorType::ContextLength,
        RequestErrorType::Network,
        RequestErrorType::Provider,
        RequestErrorType::Tool,
        RequestErrorType::Unknown,
    ];

    /// The stable snake_case name, as serialized in session files.
    pub fn as_str(&self) -> &'static str {
        match self {
            RequestErrorType::Quota => "quota",
            RequestErrorType::RateLimit => "rate_limit",
            RequestErrorType::Auth => "auth",
            RequestErrorType::ContextLength => "context_length",
            RequestErrorType::Network => "network",
            RequestErrorType::Provider => "provider",
            RequestErrorType::Tool => "tool",
            RequestErrorType::Unknown => "unknown",
        }
    }
}

/// Classify a failed model request from its error message.
/// Deterministic string/status matching only — no new
/// dependencies, no guessing beyond the words present. Order
/// matters: quota wording wins over a bare 429 (an exhausted
/// quota is not a transient rate limit), and specific phrases
/// win over generic provider 5xx. A status code only counts
/// when it appears as a status (`returned 429`, `status: 401`,
/// `(503)`), not as a random number inside an error body.
pub fn classify_request_error(message: &str) -> RequestErrorType {
    let m = message.to_ascii_lowercase();
    let has_status = |code: &str| {
        [
            "returned ",
            "status ",
            "status: ",
            "http ",
            "error ",
            "code ",
        ]
        .iter()
        .any(|prefix| m.contains(&format!("{prefix}{code}")))
            || m.contains(&format!("({code})"))
    };
    let any = |needles: &[&str]| needles.iter().any(|n| m.contains(n));

    if any(&[
        "quota",
        "resource_exhausted",
        "resource exhausted",
        "insufficient credits",
        "insufficient funds",
        "insufficient balance",
        "credit balance",
        "billing",
        "usage limit reached",
    ]) {
        return RequestErrorType::Quota;
    }
    if has_status("413")
        || any(&[
            "context length",
            "context_length",
            "context window",
            "maximum context",
            "prompt is too long",
            "input is too long",
            "too many tokens",
            "token limit exceeded",
            "payload too large",
            "request entity too large",
        ])
    {
        return RequestErrorType::ContextLength;
    }
    if has_status("401")
        || has_status("403")
        || any(&[
            "unauthorized",
            "forbidden",
            "invalid api key",
            "invalid_api_key",
            "api key not valid",
            "invalid x-api-key",
            "authentication",
            "permission denied",
            "invalid credentials",
        ])
    {
        return RequestErrorType::Auth;
    }
    if has_status("429") || any(&["rate limit", "rate_limit", "ratelimit", "too many requests"]) {
        return RequestErrorType::RateLimit;
    }
    if any(&[
        "error sending request",
        "connection refused",
        "connection reset",
        "connection error",
        "failed to connect",
        "connect error",
        "network",
        "timed out",
        "timeout",
        "dns",
        "broken pipe",
        "tls",
        "certificate",
    ]) {
        return RequestErrorType::Network;
    }
    if any(&[
        "tool execution",
        "tool error",
        "tool call failed",
        "unknown tool",
    ]) {
        return RequestErrorType::Tool;
    }
    if ["500", "502", "503", "504", "529"]
        .iter()
        .any(|code| has_status(code))
        || any(&[
            "internal server error",
            "bad gateway",
            "service unavailable",
            "overloaded",
            "provider error",
            "api_error",
            "server error",
            "upstream",
        ])
    {
        return RequestErrorType::Provider;
    }
    RequestErrorType::Unknown
}

/// Cap on the error message stored in a `RequestError` event,
/// so a provider returning a huge error page cannot bloat the
/// session file. The typed reason is the durable part; the
/// message is evidence, and 500 chars of it is plenty.
pub const MAX_REQUEST_ERROR_CHARS: usize = 500;

impl SessionEvent {
    /// Build a `RequestError` event for a failed model request:
    /// classify the message, redact secret-shaped text (the
    /// same helper memory writes use), and cap its length.
    pub fn request_error(provider: &str, model: &str, kind: &str, message: &str) -> SessionEvent {
        let redacted = crate::memory::redact_secrets(message);
        let stored = if redacted.chars().count() > MAX_REQUEST_ERROR_CHARS {
            let kept: String = redacted.chars().take(MAX_REQUEST_ERROR_CHARS).collect();
            format!("{kept}… [truncated]")
        } else {
            redacted
        };
        SessionEvent::RequestError {
            provider: provider.to_string(),
            model: model.to_string(),
            canonical_model: crate::spec::canonical_model_name(model),
            // Classify the full original message, not the
            // redacted/truncated copy stored as evidence.
            error_type: classify_request_error(message),
            message: stored,
            kind: kind.to_string(),
        }
    }
}


/// Aggregated usage over a session file's `Usage` events.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageTotals {
    pub requests: usize,
    pub usage: crate::types::Usage,
    /// `None` once any request's price was unknown.
    pub cost_usd: Option<f64>,
}

impl UsageTotals {
    /// Fraction of input tokens served from cache, when any
    /// input was recorded. `None` = no data, never 0-as-measured.
    pub fn cache_hit_rate(&self) -> Option<f64> {
        if self.usage.input_tokens == 0 {
            None
        } else {
            Some(
                self.usage.cache_read_tokens as f64
                    / self.usage.input_tokens as f64,
            )
        }
    }
}

/// Sum the `Usage` events in a session file. Missing file or no
/// usage events = zero totals (older sessions predate recording).
pub fn usage_totals(path: &Path) -> UsageTotals {
    let mut totals = UsageTotals {
        cost_usd: Some(0.0),
        ..Default::default()
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return totals;
    };
    for line in text.lines() {
        if let Ok(SessionEvent::Usage { usage, cost_usd, .. }) =
            serde_json::from_str::<SessionEvent>(line)
        {
            totals.requests += 1;
            totals.usage.add(&usage);
            totals.cost_usd = match (totals.cost_usd, cost_usd) {
                (Some(acc), Some(c)) => Some(acc + c),
                _ => None,
            };
        }
    }
    totals
}

/// Aggregated failures over a session file's `RequestError`
/// events: a total plus a count per typed reason.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ErrorTotals {
    pub total: usize,
    /// Count per type, keyed by the type's stable snake_case
    /// name. Only types that occurred are present.
    pub by_type: std::collections::BTreeMap<String, usize>,
}

impl ErrorTotals {
    /// How many failures of one type were recorded.
    pub fn count(&self, error_type: RequestErrorType) -> usize {
        self.by_type.get(error_type.as_str()).copied().unwrap_or(0)
    }

    /// One-line summary in fixed type order, e.g.
    /// `quota×2, auth×1`. Empty when nothing failed.
    pub fn summary(&self) -> String {
        RequestErrorType::ALL
            .iter()
            .filter_map(|t| {
                let n = self.count(*t);
                (n > 0).then(|| format!("{}×{n}", t.as_str()))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Sum the `RequestError` events in a session file. Missing
/// file or no error events = zero totals (older sessions
/// predate recording; zero means "none recorded", exactly as
/// with usage).
pub fn error_totals(path: &Path) -> ErrorTotals {
    let mut totals = ErrorTotals::default();
    let Ok(text) = std::fs::read_to_string(path) else {
        return totals;
    };
    for line in text.lines() {
        if let Ok(SessionEvent::RequestError { error_type, .. }) =
            serde_json::from_str::<SessionEvent>(line)
        {
            totals.total += 1;
            *totals
                .by_type
                .entry(error_type.as_str().to_string())
                .or_insert(0) += 1;
        }
    }
    totals
}

pub struct SessionWriter {
    file: std::fs::File,
    pub path: PathBuf,
}

impl SessionWriter {
    pub fn create(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("opening session file {}", path.display()))?;
        Ok(SessionWriter {
            file,
            path: path.to_path_buf(),
        })
    }

    pub fn write_event(&mut self, event: &SessionEvent) -> Result<()> {
        let line = serde_json::to_string(event)?;
        writeln!(self.file, "{line}")?;
        self.file.flush()?;
        Ok(())
    }
}

/// Default session directory: ~/.local/share/oah/sessions (or the
/// platform data dir).
pub fn sessions_dir() -> Result<PathBuf> {
    let dir = crate::paths::data_dir()
        .ok_or_else(|| anyhow::anyhow!("no data directory"))?
        .join("oah")
        .join("sessions");
    Ok(dir)
}

pub fn default_session_path() -> Result<PathBuf> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(sessions_dir()?.join(format!("session-{ts}.jsonl")))
}

/// One session file in the sessions list (`oah sessions`).
/// Entries are numbered from 1 in list order (newest first);
/// the number is how `oah sessions resume <n>` and
/// `oah chat --resume <n>` refer to the session.
#[derive(Debug, Clone)]
pub struct SessionEntry {
    pub path: PathBuf,
    /// Last-modified time of the session file.
    pub modified: std::time::SystemTime,
    /// Message count after replaying rewinds, exactly as a
    /// resume would see it. `None` when the file could not be
    /// read or holds a line that is not a session event — the
    /// list shows such a file with an honest "unknown" marker
    /// instead of dropping it (or crashing on it).
    pub message_count: Option<usize>,
    /// One-line snippet of the first user message, if the file
    /// has one in its readable prefix.
    pub first_user_snippet: Option<String>,
    /// Recorded model usage in this session (zero for sessions
    /// written before usage events existed).
    pub usage: UsageTotals,
    /// Recorded model-request failures in this session, by
    /// typed reason (zero for sessions written before error
    /// events existed).
    pub errors: ErrorTotals,
}

/// Scan one session file for the list: the message count a
/// resume would replay (message events, with rewind events
/// truncating), and the first user message's text. Any
/// unreadable or unparseable non-empty line marks the file
/// corrupt: the count becomes unknown, but a snippet found
/// before the damage is kept.
fn scan_session(
    path: &Path,
) -> (Option<usize>, Option<String>, UsageTotals, ErrorTotals) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (None, None, UsageTotals::default(), ErrorTotals::default());
    };
    let usage = usage_totals(path);
    let errors = error_totals(path);
    let mut count = 0usize;
    let mut snippet: Option<String> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<SessionEvent>(line) {
            Ok(SessionEvent::Message { message }) => {
                count += 1;
                if snippet.is_none() && message.role == crate::types::Role::User {
                    let text = message.text();
                    let text = text.trim();
                    if !text.is_empty() {
                        snippet = Some(text.split_whitespace().collect::<Vec<_>>().join(" "));
                    }
                }
            }
            Ok(SessionEvent::Rewind { keep_messages, .. }) => {
                count = count.min(keep_messages);
            }
            Ok(_) => {}
            Err(_) => return (None, snippet, usage, errors),
        }
    }
    (Some(count), snippet, usage, errors)
}

/// List the sessions in `dir`, newest first (ties broken by
/// file name, so the order — and therefore the numbering — is
/// deterministic). A missing directory is an empty list, not
/// an error. Only `*.jsonl` files count as sessions.
pub fn list_sessions_in(dir: &Path) -> Vec<SessionEntry> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<SessionEntry> = read
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file() && p.extension().map(|e| e == "jsonl").unwrap_or(false)
        })
        .map(|path| {
            let modified = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let (message_count, first_user_snippet, usage, errors) =
                scan_session(&path);
            SessionEntry {
                path,
                modified,
                message_count,
                first_user_snippet,
                usage,
                errors,
            }
        })
        .collect();
    entries.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    entries
}

/// List the sessions in the default sessions directory.
pub fn list_sessions() -> Result<Vec<SessionEntry>> {
    Ok(list_sessions_in(&sessions_dir()?))
}

/// Resolve a 1-based session number (as printed by
/// `oah sessions`) to its file. Out-of-range numbers are a
/// clear error naming the valid range — never a panic.
pub fn resolve_session_number_in(dir: &Path, number: usize) -> Result<PathBuf> {
    let entries = list_sessions_in(dir);
    if entries.is_empty() {
        return Err(anyhow::anyhow!(
            "no sessions yet in {} — start one with: oah chat",
            dir.display()
        ));
    }
    if number == 0 || number > entries.len() {
        return Err(anyhow::anyhow!(
            "session #{number} does not exist — there are {} session{} (numbers 1..={}); see: oah sessions",
            entries.len(),
            if entries.len() == 1 { "" } else { "s" },
            entries.len()
        ));
    }
    Ok(entries[number - 1].path.clone())
}

/// Resolve a 1-based session number in the default sessions
/// directory.
pub fn resolve_session_number(number: usize) -> Result<PathBuf> {
    resolve_session_number_in(&sessions_dir()?, number)
}

/// Resolve a `--resume` value: an existing path always wins;
/// otherwise a bare number (`--resume 3`) resolves through
/// the sessions list in `dir`; anything else is returned
/// unchanged, so the caller's read produces its usual error
/// for a missing file.
pub fn resolve_resume_arg_in(dir: &Path, value: &Path) -> Result<PathBuf> {
    if value.exists() {
        return Ok(value.to_path_buf());
    }
    let bare = value.components().count() == 1;
    if bare {
        if let Some(name) = value.file_name().and_then(|n| n.to_str()) {
            if let Ok(number) = name.parse::<usize>() {
                return resolve_session_number_in(dir, number);
            }
        }
    }
    Ok(value.to_path_buf())
}

/// Resolve a `--resume` value against the default sessions
/// directory (see `resolve_resume_arg_in`). Values that are
/// neither an existing path nor a bare number pass through
/// untouched, without needing the sessions directory at all.
pub fn resolve_resume_arg(value: &Path) -> Result<PathBuf> {
    if value.exists() {
        return Ok(value.to_path_buf());
    }
    let bare_number = value.components().count() == 1
        && value
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.parse::<usize>().is_ok())
            .unwrap_or(false);
    if !bare_number {
        return Ok(value.to_path_buf());
    }
    resolve_resume_arg_in(&sessions_dir()?, value)
}

/// The 1-based list number of a session file, when the file
/// lives in the default sessions directory (the number a
/// later `oah sessions` will show for it — until a newer
/// session takes the top spot). `None` for session files
/// outside that directory, which have no number.
pub fn session_number(path: &Path) -> Option<usize> {
    let dir = sessions_dir().ok()?;
    let parent = path.parent()?;
    let in_dir = parent == dir.as_path()
        || std::fs::canonicalize(parent).ok().as_deref()
            == std::fs::canonicalize(&dir).ok().as_deref();
    if !in_dir {
        return None;
    }
    let name = path.file_name()?;
    list_sessions_in(&dir)
        .iter()
        .position(|e| e.path.file_name() == Some(name))
        .map(|i| i + 1)
}

/// The pending human wait in a session file, if any: the most
/// recent `HumanWait` block that no `HumanWaitResolved` closed.
/// This is how a resume knows the session is paused on a human
/// action (and exactly which step to retry) rather than merely
/// unfinished. An unreadable file has no pending wait.
pub fn pending_human_wait(path: &Path) -> Option<crate::humanwait::HumanBlock> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut pending = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<SessionEvent>(line) {
            Ok(SessionEvent::HumanWait { block }) => pending = Some(block),
            Ok(SessionEvent::HumanWaitResolved { .. }) => pending = None,
            _ => {}
        }
    }
    pending
}

/// Load all messages from a session file (for resume).
pub fn load_messages(path: &Path) -> Result<Vec<Message>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading session {}", path.display()))?;
    let mut messages = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<SessionEvent>(line) {
            Ok(SessionEvent::Message { message }) => messages.push(message),
            Ok(SessionEvent::Rewind { keep_messages, .. }) => {
                messages.truncate(keep_messages);
            }
            _ => {}
        }
    }
    Ok(messages)
}

/// Build a handoff brief from the recorded transcript itself —
/// never from agent-written notes. Deterministic, no model call:
/// the goal is the first user message verbatim, files touched
/// come from tool-call inputs, failures from error tool results
/// and typed request errors, and any compaction summary is
/// attached only as a labelled claim. Secret-shaped text is
/// redacted with the same helper memory writes use.
pub fn render_handoff(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading session {}", path.display()))?;
    let clean = |s: &str, cap: usize| -> String {
        let r = crate::memory::redact_secrets(s.trim());
        if r.chars().count() > cap {
            format!("{}…", r.chars().take(cap).collect::<String>())
        } else { r }
    };
    let mut goal: Option<String> = None;
    let mut last_user: Option<String> = None;
    let mut last_assistant: Option<String> = None;
    let mut files: Vec<String> = Vec::new();
    let mut tool_counts: Vec<(String, usize)> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut summary_claim: Option<String> = None;
    let mut stop: Option<String> = None;
    let mut messages = 0usize;
    for line in text.lines() {
        if line.trim().is_empty() { continue; }
        match serde_json::from_str::<SessionEvent>(line) {
            Ok(SessionEvent::Message { message }) => {
                messages += 1;
                let t = message.text();
                match message.role {
                    crate::types::Role::User if !t.trim().is_empty() => {
                        if goal.is_none() { goal = Some(clean(&t, 600)); }
                        last_user = Some(clean(&t, 600));
                    }
                    crate::types::Role::Assistant if !t.trim().is_empty() => {
                        last_assistant = Some(clean(&t, 600));
                    }
                    _ => {}
                }
                for (_, name, input) in message.tool_uses() {
                    match tool_counts.iter_mut().find(|(n, _)| *n == name) {
                        Some(e) => e.1 += 1,
                        None => tool_counts.push((name.clone(), 1)),
                    }
                    for key in ["path", "file_path", "file"] {
                        if let Some(p) = input.get(key).and_then(|v| v.as_str()) {
                            let p = clean(p, 200);
                            if !files.contains(&p) { files.push(p); }
                        }
                    }
                }
                for c in &message.content {
                    if let crate::types::Content::ToolResult { content, is_error: true, .. } = c {
                        failures.push(clean(content, 200));
                    }
                }
            }
            Ok(SessionEvent::Compaction { summary, .. }) => {
                summary_claim = Some(clean(&summary, 800));
            }
            Ok(SessionEvent::RequestError { error_type, message, .. }) => {
                errors.push(format!("{error_type:?}: {}", clean(&message, 200)));
            }
            Ok(SessionEvent::Stop { reason }) => stop = Some(clean(&reason, 200)),
            _ => {}
        }
    }
    let mut out = String::from("# Session handoff (built from the transcript)\n\n");
    out.push_str(&format!("- Session file: `{}`\n- Messages recorded: {messages}\n", path.display()));
    if let Some(s) = &stop { out.push_str(&format!("- Stop reason: {s}\n")); }
    if let Some(w) = pending_human_wait(path) {
        out.push_str(&format!("- **Pending human wait:** {}\n", clean(&w.instructions, 300)));
    }
    out.push_str("\n## Goal (first user message, verbatim)\n\n");
    out.push_str(goal.as_deref().unwrap_or("(no user message recorded)"));
    if let (Some(l), Some(g)) = (&last_user, &goal) {
        if l != g {
            out.push_str("\n\n## Latest user message\n\n");
            out.push_str(l);
        }
    }
    out.push_str("\n\n## Files touched (from tool calls)\n\n");
    if files.is_empty() { out.push_str("(none recorded)\n"); }
    for f in files.iter().take(50) { out.push_str(&format!("- `{f}`\n")); }
    if files.len() > 50 { out.push_str(&format!("- …and {} more\n", files.len() - 50)); }
    if !tool_counts.is_empty() {
        out.push_str("\n## Tools used\n\n");
        for (n, c) in &tool_counts { out.push_str(&format!("- {n} ×{c}\n")); }
    }
    if !failures.is_empty() || !errors.is_empty() {
        out.push_str("\n## Failures recorded\n\n");
        for f in failures.iter().take(20) { out.push_str(&format!("- tool error: {f}\n")); }
        for e in errors.iter().take(20) { out.push_str(&format!("- request error: {e}\n")); }
    }
    if let Some(a) = &last_assistant {
        out.push_str("\n## Last assistant message (claim, not proof)\n\n");
        out.push_str(a);
        out.push('\n');
    }
    if let Some(s) = &summary_claim {
        out.push_str("\n## Compaction summary (agent-written claim, labelled)\n\n");
        out.push_str(s);
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Role;

    fn fixture_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oah-sess-list-{tag}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Write a session file with the given events and a pinned
    /// mtime (seconds after the epoch), so list ordering is
    /// deterministic without sleeps.
    fn write_fixture(
        dir: &Path,
        name: &str,
        events: &[SessionEvent],
        mtime_secs: u64,
    ) -> PathBuf {
        let path = dir.join(name);
        let mut w = SessionWriter::create(&path).unwrap();
        for e in events {
            w.write_event(e).unwrap();
        }
        drop(w);
        let f = std::fs::File::open(&path).unwrap();
        f.set_modified(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(mtime_secs),
        )
        .unwrap();
        path
    }

    #[test]
    fn usage_events_roundtrip_and_aggregate_with_cache() {
        let dir = fixture_dir("usage");
        let path = write_fixture(
            &dir,
            "u.jsonl",
            &[
                msg(Message::user_text("task")),
                SessionEvent::Usage {
                    provider: "anthropic".into(),
                    model: "claude-sonnet-4-5".into(),
                    canonical_model: "claude-sonnet-4-5".into(),
                    usage: crate::types::Usage {
                        input_tokens: 1000,
                        output_tokens: 200,
                        cache_read_tokens: 800,
                        cache_write_tokens: 100,
                    },
                    cost_usd: Some(0.01),
                    latency_ms: 120.0,
                    kind: "executor".into(),
                },
                SessionEvent::Usage {
                    provider: "anthropic".into(),
                    model: "claude-sonnet-4-5".into(),
                    canonical_model: "claude-sonnet-4-5".into(),
                    usage: crate::types::Usage {
                        input_tokens: 500,
                        output_tokens: 100,
                        cache_read_tokens: 400,
                        cache_write_tokens: 0,
                    },
                    cost_usd: None,
                    latency_ms: 90.0,
                    kind: "critic".into(),
                },
            ],
            1_000,
        );
        let totals = usage_totals(&path);
        assert_eq!(totals.requests, 2);
        assert_eq!(totals.usage.input_tokens, 1500);
        assert_eq!(totals.usage.cache_read_tokens, 1200);
        assert_eq!(totals.cache_hit_rate(), Some(0.8));
        // One unknown price poisons the total — never $0-as-free.
        assert_eq!(totals.cost_usd, None);
        // Usage events do not disturb message replay or listing.
        assert_eq!(load_messages(&path).unwrap().len(), 1);
        let entries = list_sessions_in(&dir);
        assert_eq!(entries[0].usage.requests, 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn msg(message: Message) -> SessionEvent {
        SessionEvent::Message { message }
    }

    #[test]
    fn classify_request_error_covers_each_type() {
        use RequestErrorType::*;
        let cases = [
            // Quota wording wins over the bare 429 it rides on:
            // an exhausted quota is not a transient rate limit.
            (
                "gemini returned 429 Too Many Requests: quota exceeded for this project",
                Quota,
            ),
            ("RESOURCE_EXHAUSTED: check your billing", Quota),
            (
                "anthropic returned 429 Too Many Requests: rate limit reached",
                RateLimit,
            ),
            ("too many requests, slow down", RateLimit),
            ("openai returned 401 Unauthorized: invalid api key", Auth),
            ("returned 403 Forbidden", Auth),
            (
                "prompt is too long: exceeds the context window",
                ContextLength,
            ),
            ("maximum context length is 200000 tokens", ContextLength),
            ("error sending request: connection refused", Network),
            ("request timed out after 120s", Network),
            ("returned 503 Service Unavailable", Provider),
            ("the model is overloaded, try again later", Provider),
            ("tool execution failed: unknown tool 'frobnicate'", Tool),
            ("something entirely unexpected happened", Unknown),
            // A number inside an error body is not a status:
            // this is a provider 500 whose body mentions 429.
            (
                "provider returned 500 Internal Server Error: request id 429123",
                Provider,
            ),
        ];
        for (message, expected) in cases {
            assert_eq!(
                classify_request_error(message),
                expected,
                "message: {message}"
            );
        }
    }

    #[test]
    fn request_error_events_roundtrip_and_aggregate_by_type() {
        let dir = fixture_dir("errors");
        let path = write_fixture(
            &dir,
            "e.jsonl",
            &[
                msg(Message::user_text("task")),
                SessionEvent::request_error(
                    "gemini",
                    "gemini-3.5-flash-lite",
                    "executor",
                    "gemini returned 429 Too Many Requests: quota exceeded",
                ),
                SessionEvent::request_error(
                    "gemini",
                    "gemini-3.5-flash-lite",
                    "executor",
                    "gemini returned 429 Too Many Requests: quota exceeded again",
                ),
                SessionEvent::request_error(
                    "anthropic",
                    "claude-sonnet-4-5",
                    "critic",
                    "anthropic returned 401 Unauthorized",
                ),
            ],
            1_000,
        );
        // The event serializes with its stable type names.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"type\":\"request_error\""), "{text}");
        assert!(text.contains("\"error_type\":\"quota\""), "{text}");
        assert!(text.contains("\"error_type\":\"auth\""), "{text}");
        // Aggregation counts by type, in fixed summary order.
        let totals = error_totals(&path);
        assert_eq!(totals.total, 3);
        assert_eq!(totals.count(RequestErrorType::Quota), 2);
        assert_eq!(totals.count(RequestErrorType::Auth), 1);
        assert_eq!(totals.count(RequestErrorType::Network), 0);
        assert_eq!(totals.summary(), "quota×2, auth×1");
        // Error events do not disturb message replay or listing.
        assert_eq!(load_messages(&path).unwrap().len(), 1);
        let entries = list_sessions_in(&dir);
        assert_eq!(entries[0].errors.total, 3);
        assert_eq!(entries[0].message_count, Some(1));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sessions_without_error_events_read_as_zero_errors() {
        // An older session: messages and a stop, no error
        // events (they did not exist when it was written).
        let dir = fixture_dir("no-errors");
        let path = write_fixture(
            &dir,
            "old.jsonl",
            &[
                msg(Message::user_text("old task")),
                msg(Message::assistant_text("done")),
                SessionEvent::Stop {
                    reason: "completed".into(),
                },
            ],
            1_000,
        );
        let totals = error_totals(&path);
        assert_eq!(totals.total, 0);
        assert!(totals.by_type.is_empty());
        assert_eq!(totals.summary(), "");
        // A missing file is zero too, never an error.
        assert_eq!(error_totals(&dir.join("nope.jsonl")).total, 0);
        let entries = list_sessions_in(&dir);
        assert_eq!(entries[0].errors.total, 0);
        assert_eq!(load_messages(&path).unwrap().len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn request_error_message_is_redacted_and_capped() {
        let secret = "bearer abcdefghijklmnopqrstuvwxyz0123456789";
        let long = format!("quota exceeded {secret} {}", "x".repeat(2_000));
        let event = SessionEvent::request_error("gemini", "m", "executor", &long);
        let SessionEvent::RequestError {
            error_type,
            message,
            ..
        } = event
        else {
            panic!("request_error must build a RequestError event");
        };
        // Classified from the full message, stored redacted+capped.
        assert_eq!(error_type, RequestErrorType::Quota);
        assert!(message.contains("[redacted-secret]"), "{message}");
        assert!(!message.contains("abcdefghijklmnopqrstuvwxyz"), "{message}");
        assert!(message.ends_with("… [truncated]"), "{message}");
        assert!(
            message.chars().count() <= MAX_REQUEST_ERROR_CHARS + "… [truncated]".chars().count()
        );
    }


    #[test]
    fn list_sessions_orders_newest_first_with_counts_and_snippets() {
        let dir = fixture_dir("order");
        let older = write_fixture(
            &dir,
            "older.jsonl",
            &[
                msg(Message::user_text("fix the flaky test\nplease")),
                msg(Message::assistant_text("on it")),
            ],
            1_000,
        );
        // A rewind mid-file: the count is what a resume replays
        // (3 messages, truncate to 1, then 1 more = 2).
        let middle = write_fixture(
            &dir,
            "middle.jsonl",
            &[
                msg(Message::user_text("one")),
                msg(Message::assistant_text("two")),
                msg(Message::user_text("three")),
                SessionEvent::Rewind {
                    checkpoint_id: "cp-1".into(),
                    keep_messages: 1,
                },
                msg(Message::user_text("four")),
            ],
            2_000,
        );
        let newest = write_fixture(
            &dir,
            "newest.jsonl",
            &[msg(Message::user_text("newest task"))],
            3_000,
        );
        // Non-session files in the dir are ignored.
        std::fs::write(dir.join("notes.txt"), "not a session").unwrap();

        let entries = list_sessions_in(&dir);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].path, newest);
        assert_eq!(entries[1].path, middle);
        assert_eq!(entries[2].path, older);
        assert_eq!(entries[0].message_count, Some(1));
        assert_eq!(entries[1].message_count, Some(2));
        assert_eq!(entries[2].message_count, Some(2));
        assert_eq!(
            entries[2].first_user_snippet.as_deref(),
            Some("fix the flaky test please"),
            "snippet is the first user message, collapsed to one line"
        );
        assert_eq!(entries[1].first_user_snippet.as_deref(), Some("one"));
        // Numbers resolve through the same list, 1-based.
        assert_eq!(resolve_session_number_in(&dir, 1).unwrap(), newest);
        assert_eq!(resolve_session_number_in(&dir, 3).unwrap(), older);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn list_sessions_missing_dir_is_empty_not_an_error() {
        let dir = fixture_dir("missing").join("does-not-exist");
        assert!(list_sessions_in(&dir).is_empty());
        let err = resolve_session_number_in(&dir, 1).unwrap_err();
        assert!(err.to_string().contains("no sessions yet"), "err: {err}");
    }

    #[test]
    fn list_sessions_marks_corrupt_files_with_unknown_count() {
        let dir = fixture_dir("corrupt");
        // Damage after a valid first message: the file is
        // listed, the count is unknown, the snippet survives.
        let broken = dir.join("broken.jsonl");
        std::fs::write(
            &broken,
            format!(
                "{}\nthis is not json\n{}\n",
                serde_json::to_string(&msg(Message::user_text("before the damage"))).unwrap(),
                serde_json::to_string(&msg(Message::user_text("after"))).unwrap(),
            ),
        )
        .unwrap();
        // Pure garbage: no count, no snippet — still listed.
        std::fs::write(dir.join("garbage.jsonl"), "nonsense\n").unwrap();

        let entries = list_sessions_in(&dir);
        assert_eq!(entries.len(), 2, "corrupt files are listed, not dropped");
        let broken_entry = entries
            .iter()
            .find(|e| e.path == broken)
            .expect("broken session listed");
        assert_eq!(broken_entry.message_count, None);
        assert_eq!(
            broken_entry.first_user_snippet.as_deref(),
            Some("before the damage")
        );
        let garbage_entry = entries
            .iter()
            .find(|e| e.path.ends_with("garbage.jsonl"))
            .expect("garbage session listed");
        assert_eq!(garbage_entry.message_count, None);
        assert_eq!(garbage_entry.first_user_snippet, None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resolve_session_number_names_the_valid_range() {
        let dir = fixture_dir("range");
        write_fixture(&dir, "a.jsonl", &[msg(Message::user_text("a"))], 1_000);
        write_fixture(&dir, "b.jsonl", &[msg(Message::user_text("b"))], 2_000);
        for bad in [0usize, 3] {
            let err = resolve_session_number_in(&dir, bad).unwrap_err();
            assert!(
                err.to_string().contains("numbers 1..=2"),
                "err for {bad}: {err}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resolve_resume_arg_number_and_passthrough() {
        let dir = fixture_dir("resume-arg");
        let first = write_fixture(&dir, "a.jsonl", &[msg(Message::user_text("a"))], 1_000);
        write_fixture(&dir, "b.jsonl", &[msg(Message::user_text("b"))], 2_000);
        // A bare number resolves through the list (1 = newest).
        assert_eq!(
            resolve_resume_arg_in(&dir, Path::new("2")).unwrap(),
            first,
            "session #2 is the older file"
        );
        // An out-of-range number is a clear error, not a panic.
        let err = resolve_resume_arg_in(&dir, Path::new("9")).unwrap_err();
        assert!(err.to_string().contains("numbers 1..=2"), "err: {err}");
        // Non-numbers and paths pass through unchanged.
        assert_eq!(
            resolve_resume_arg_in(&dir, Path::new("hello")).unwrap(),
            PathBuf::from("hello")
        );
        assert_eq!(
            resolve_resume_arg_in(&dir, Path::new("no/such/file.jsonl")).unwrap(),
            PathBuf::from("no/such/file.jsonl")
        );
        // An existing file wins over number resolution: a real
        // file named "2" is returned as itself.
        let scratch = fixture_dir("resume-arg-scratch");
        let two = scratch.join("2");
        std::fs::write(&two, "not even jsonl").unwrap();
        assert_eq!(resolve_resume_arg_in(&dir, &two).unwrap(), two);
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&scratch).ok();
    }

    #[test]
    fn session_roundtrip() {
        let dir = std::env::temp_dir().join(format!("oah-sess-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let mut w = SessionWriter::create(&path).unwrap();
        w.write_event(&SessionEvent::SessionStart {
            session_id: "s1".into(),
            provider: "fake".into(),
            model: "fake-1".into(),
            started_at: 1.0,
        })
        .unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::user_text("hello"),
        })
        .unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::assistant_text("hi"),
        })
        .unwrap();
        drop(w);
        let msgs = load_messages(&path).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[1].text(), "hi");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pending_human_wait_tracks_unresolved_blocks() {
        use crate::humanwait::HumanBlock;
        let dir = std::env::temp_dir().join(format!("oah-sess-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let block = HumanBlock {
            tool: "bash".into(),
            command: "gcloud alloydb instances list".into(),
            input: serde_json::json!({"command": "gcloud alloydb instances list"}),
            instructions: "gcloud auth login".into(),
            reason: "phrase: cannot prompt during non-interactive".into(),
            detail: "Reauthentication failed".into(),
        };
        let w = SessionWriter::create(&path).unwrap();
        // No wait recorded: nothing pending.
        drop(w);
        assert!(pending_human_wait(&path).is_none());
        let mut w = SessionWriter::create(&path).unwrap();
        w.write_event(&SessionEvent::HumanWait {
            block: block.clone(),
        })
        .unwrap();
        drop(w);
        let pending = pending_human_wait(&path).expect("an unresolved wait is pending");
        assert_eq!(pending, block);
        // A resolution closes it.
        let mut w = SessionWriter::create(&path).unwrap();
        w.write_event(&SessionEvent::HumanWaitResolved {
            resolution: "done".into(),
        })
        .unwrap();
        drop(w);
        assert!(pending_human_wait(&path).is_none());
        // A later wait re-opens the pending state, with the
        // LATEST block (a retry that hit the wall again).
        let mut block2 = block.clone();
        block2.detail = "still reauthentication failed".into();
        let mut w = SessionWriter::create(&path).unwrap();
        w.write_event(&SessionEvent::HumanWait {
            block: block2.clone(),
        })
        .unwrap();
        drop(w);
        assert_eq!(pending_human_wait(&path), Some(block2));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rewind_event_truncates_on_replay() {
        // A recorded rewind must survive resume: replaying the
        // session yields the truncated history, not the rewound
        // turns resurrected.
        let dir = std::env::temp_dir().join(format!("oah-sess-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let mut w = SessionWriter::create(&path).unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::user_text("one"),
        })
        .unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::assistant_text("two"),
        })
        .unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::user_text("three"),
        })
        .unwrap();
        w.write_event(&SessionEvent::Rewind {
            checkpoint_id: "cp-1".into(),
            keep_messages: 1,
        })
        .unwrap();
        w.write_event(&SessionEvent::Message {
            message: Message::user_text("four"),
        })
        .unwrap();
        drop(w);
        let msgs = load_messages(&path).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].text(), "one");
        assert_eq!(msgs[1].text(), "four");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn handoff_is_built_from_transcript_and_redacts() {
        let dir = fixture_dir("handoff");
        let path = write_fixture(&dir, "h.jsonl", &[
            msg(Message::user_text("fix the parser, key is sk-1234567890abcdefghij")),
            msg(Message { role: Role::Assistant, content: vec![
                crate::types::Content::ToolUse { id: "1".into(), name: "write_file".into(),
                    input: serde_json::json!({"path": "src/parser.rs"}), thought_signature: None },
            ]}),
            msg(Message { role: Role::User, content: vec![
                crate::types::Content::ToolResult { tool_use_id: "1".into(),
                    content: "permission denied".into(), is_error: true },
            ]}),
            SessionEvent::Compaction { dropped_messages: 3, summary: "agent claims done".into() },
            SessionEvent::Stop { reason: "budget".into() },
        ], 100);
        let h = render_handoff(&path).unwrap();
        assert!(h.contains("fix the parser"), "{h}");
        assert!(!h.contains("sk-1234567890"), "secret redacted: {h}");
        assert!(h.contains("src/parser.rs"));
        assert!(h.contains("permission denied"));
        assert!(h.contains("agent-written claim"), "summary labelled: {h}");
        assert!(h.contains("Stop reason: budget"));
    }
}
