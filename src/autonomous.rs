//! `oah auto`: completion-driven autonomous runs. The harness
//! plans the task as a graph of tracks, spawns parallel worker
//! subagents for the independent ones, retries and replans around
//! failures, and verifies completion against evidence — and keeps
//! going on its own. It stops only when the task is *verifiably*
//! complete, when it genuinely cannot move forward without a
//! human, or when a configured cap stops it (honestly, as NOT
//! complete). See `docs/AUTONOMOUS.md`.
//!
//! This module holds the pieces that do not need an agent: the
//! caps, the persisted run state (task graph + per-track
//! status/attempts + the pending human ask), the readiness and
//! stop decisions, and the summary rendering. The driver lives in
//! `main.rs` (`cmd_auto`), where agents are built — the same
//! split as `looping.rs` / `cmd_loop`.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::humanwait::HumanBlock;
use crate::orchestrator::{SwarmPlan, Track};
use crate::types::Usage;

pub const DEFAULT_MAX_ROUNDS: usize = 8;
pub const DEFAULT_MAX_TRACK_ATTEMPTS: usize = 3;
pub const DEFAULT_MAX_WALL_SECS: u64 = 3600;

/// How much of a track's last worker output the state keeps (it
/// feeds retry prompts and the final report; the full text lives
/// in the run's trace).
const LAST_OUTPUT_CAP: usize = 4_000;

// ------------------------------------------------------------------ caps

/// The leash for one autonomous run. Rounds/attempts/wall are
/// auto's own; the token/cost budgets are the run's budgets,
/// tracked across the whole run (planner, workers, verifiers)
/// with `looping::LoopBudget`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AutoCaps {
    pub max_rounds: usize,
    pub max_track_attempts: usize,
    pub max_wall_secs: Option<u64>,
    pub token_budget: Option<u64>,
    pub cost_budget_usd: Option<f64>,
}

impl Default for AutoCaps {
    fn default() -> Self {
        AutoCaps {
            max_rounds: DEFAULT_MAX_ROUNDS,
            max_track_attempts: DEFAULT_MAX_TRACK_ATTEMPTS,
            max_wall_secs: Some(DEFAULT_MAX_WALL_SECS),
            token_budget: None,
            cost_budget_usd: None,
        }
    }
}

impl AutoCaps {
    /// Fail closed on nonsense: a zero cap is a configuration
    /// error, never an infinite loop (the loop-mode rule).
    pub fn validate(&self) -> Result<()> {
        if self.max_rounds == 0 {
            return Err(anyhow!("auto: max_rounds must be at least 1"));
        }
        if self.max_track_attempts == 0 {
            return Err(anyhow!("auto: max_track_attempts must be at least 1"));
        }
        if self.max_wall_secs == Some(0) {
            return Err(anyhow!("auto: max_wall_secs must be at least 1"));
        }
        Ok(())
    }

    /// The caps banner printed before any model spend, so the
    /// user knows the leash length before the run starts.
    pub fn describe(&self) -> String {
        let tokens = match self.token_budget {
            Some(n) => format!("{n} tokens"),
            None => "no token budget".to_string(),
        };
        let cost = match self.cost_budget_usd {
            Some(v) => format!("${v:.2}"),
            None => "no cost budget".to_string(),
        };
        let wall = match self.max_wall_secs {
            Some(s) => format!("{s}s wall clock"),
            None => "no wall-clock cap".to_string(),
        };
        format!(
            "rounds ≤ {} · per-track attempts ≤ {} · {} · {} · {}",
            self.max_rounds, self.max_track_attempts, tokens, cost, wall
        )
    }

    /// The caps as stated to the models working the run
    /// (planner, workers): the real limits, once, in plain
    /// words, so a model can plan inside them. Deliberately NOT
    /// a countdown — nothing re-states shrinking remainders
    /// mid-run; a visible-but-shrinking budget teaches a model
    /// to rush, hand off early, or quit. The caps are enforced
    /// by the harness whether or not the model tracks them.
    pub fn model_note(&self) -> String {
        format!(
            "Run limits (hard stops, enforced by the harness; plan inside them): {}",
            self.describe()
        )
    }
}

// ----------------------------------------------------------------- state

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackStatus {
    /// Not done; runnable once its blockers are done.
    Pending,
    Done,
    /// Paused on a human (see the track's `ask`).
    HumanBlocked,
    /// Failed `max_track_attempts` times; only a human decision
    /// (or a replan that replaces the track) moves it now.
    Exhausted,
    /// Dropped by the human at a resume. Terminal: the work is
    /// NOT done, and dependents are stranded.
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackState {
    pub name: String,
    pub status: TrackStatus,
    /// Failed attempts so far. Reset only by a human resume —
    /// never by the harness itself.
    pub attempts: usize,
    #[serde(default)]
    pub last_stop: Option<String>,
    /// The last worker output (tail-capped), for retry prompts.
    #[serde(default)]
    pub last_output: String,
    /// A note on how the track reached a terminal state, e.g.
    /// "completed by the human" or "dropped by the human".
    #[serde(default)]
    pub note: Option<String>,
    /// Why the track waits on a human, when `HumanBlocked`.
    #[serde(default)]
    pub ask: Option<AutoAsk>,
}

impl TrackState {
    fn fresh(name: &str) -> Self {
        TrackState {
            name: name.to_string(),
            status: TrackStatus::Pending,
            attempts: 0,
            last_stop: None,
            last_output: String::new(),
            note: None,
            ask: None,
        }
    }
}

/// The four ways an autonomous run can genuinely need a human.
/// Each renders as a `(blocked_command, human_action)` pair for
/// the trace's `human_wait` meta, so artifact bundles and the
/// outcomes ledger carry an auto pause exactly like a run-mode
/// pause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AutoAsk {
    /// A worker's step is blocked on an out-of-band human action
    /// (an interactive sign-in — the `humanwait.rs` case).
    StepBlock { track: String, block: HumanBlock },
    /// The track is itself a human-only procedure; no worker was
    /// ever spawned for it.
    HumanOnlyTrack { track: String, task: String },
    /// A worker was denied human-only actions at the gate and
    /// the track cannot complete without them.
    GateDenied {
        track: String,
        subjects: Vec<String>,
    },
    /// The track exhausted its attempts and no alternative path
    /// exists: the human must decide (guidance, scope change, or
    /// dropping the track).
    DecisionNeeded {
        track: String,
        failure: String,
        attempts: usize,
    },
}

impl AutoAsk {
    pub fn track(&self) -> &str {
        match self {
            AutoAsk::StepBlock { track, .. }
            | AutoAsk::HumanOnlyTrack { track, .. }
            | AutoAsk::GateDenied { track, .. }
            | AutoAsk::DecisionNeeded { track, .. } => track,
        }
    }

    /// The (blocked command, human action) pair for the trace
    /// `human_wait` meta and the artifact bundle.
    pub fn human_wait_pair(&self) -> (String, String) {
        match self {
            AutoAsk::StepBlock { block, .. } => {
                (block.command.clone(), block.instructions.clone())
            }
            AutoAsk::HumanOnlyTrack { track, task } => (
                format!("track '{track}' (human-only procedure)"),
                format!("do this yourself, then resume: {task}"),
            ),
            AutoAsk::GateDenied { track, subjects } => (
                format!(
                    "track '{track}' — denied human-only action(s): {}",
                    subjects.join("; ")
                ),
                "do the action yourself (or re-run with --approve-all), then resume".to_string(),
            ),
            AutoAsk::DecisionNeeded {
                track,
                failure,
                attempts,
            } => (
                format!("track '{track}' failed {attempts} attempt(s): {failure}"),
                format!(
                    "decide how track '{track}' should proceed — resume to retry it, or drop it at the resume prompt"
                ),
            ),
        }
    }

    /// The ask in words, for the summary and the resume panel.
    pub fn describe(&self) -> String {
        let (what, action) = self.human_wait_pair();
        format!("{what} — {action}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoStatus {
    Running,
    /// Verification passed. The only success.
    Complete,
    WaitingHuman,
    /// A configured cap stopped the run. NOT complete.
    CapStop,
    /// The run ended with work knowingly undone (a human dropped
    /// a track, stranding its dependents). NOT complete.
    Incomplete,
    /// The driver itself could not proceed (e.g. planning failed
    /// repeatedly). NOT complete.
    Failed,
}

impl AutoStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            AutoStatus::Running => "running",
            AutoStatus::Complete => "completed",
            AutoStatus::WaitingHuman => "waiting_human",
            AutoStatus::CapStop => "cap_stop",
            AutoStatus::Incomplete => "incomplete",
            AutoStatus::Failed => "failed",
        }
    }

    /// The trace status this run status records as: downstream
    /// records (outcomes, artifacts) inherit these labels.
    pub fn trace_status(&self) -> &'static str {
        match self {
            AutoStatus::Complete => "completed",
            AutoStatus::WaitingHuman => crate::humanwait::WAITING_HUMAN_STATUS,
            AutoStatus::Failed => "failed",
            _ => "incomplete",
        }
    }

    pub fn success(&self) -> bool {
        matches!(self, AutoStatus::Complete)
    }
}

/// One verification pass over the finished work.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifyRecord {
    pub round: usize,
    /// What judged: `check: <cmd>`, `checks ([[checks]])`, or
    /// `verifier`.
    pub source: String,
    pub passed: bool,
    /// The verdict in one line (or the failing checks' names).
    pub summary: String,
}

// ------------------------------------------------------- harness issues

/// The kinds of problem that are wrong with the *harness or its
/// environment*, not with the work itself: a file the run was
/// told exists does not, a credential is dead, a tool fails
/// without saying why, an MCP server cannot be reached. An
/// unattended run has no one watching it hit these, so they are
/// recorded on the state ([`AutoState::harness_issues`]) and
/// rendered in the summary — the operator's evidence that a
/// stop was the environment, not the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessIssueKind {
    MissingFile,
    DeadCredential,
    ToolFailure,
    McpUnreachable,
    ProviderError,
    Other,
}

impl HarnessIssueKind {
    pub fn label(&self) -> &'static str {
        match self {
            HarnessIssueKind::MissingFile => "missing file",
            HarnessIssueKind::DeadCredential => "dead credential",
            HarnessIssueKind::ToolFailure => "tool failure",
            HarnessIssueKind::McpUnreachable => "MCP server unreachable",
            HarnessIssueKind::ProviderError => "provider error",
            HarnessIssueKind::Other => "harness problem",
        }
    }
}

/// One recorded harness/environment problem.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HarnessIssue {
    pub kind: HarnessIssueKind,
    /// The track that hit it, when known.
    #[serde(default)]
    pub track: Option<String>,
    /// The round in which it was recorded.
    pub round: usize,
    /// What happened, in one line (tail-capped).
    pub detail: String,
}

/// Best-effort classification of a failure text as a
/// harness/environment problem. Deliberately conservative: a
/// plain task failure (a check that failed, work that did not
/// meet its criteria) classifies as `None` — only text that
/// names the environment earns a kind. Heuristic by nature; the
/// recorded detail keeps the original words, so a wrong label
/// never hides what actually happened.
pub fn classify_harness_issue(text: &str) -> Option<HarnessIssueKind> {
    let t = text.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| t.contains(n));
    if t.contains("mcp")
        && has(&[
            "connect",
            "unreachable",
            "refused",
            "timed out",
            "timeout",
            "failed to start",
            "no such server",
            "not reachable",
        ])
    {
        return Some(HarnessIssueKind::McpUnreachable);
    }
    if has(&[
        "no such file or directory",
        "file not found",
        "cannot find the file",
        "path does not exist",
    ]) {
        return Some(HarnessIssueKind::MissingFile);
    }
    if has(&[
        "invalid api key",
        "api key is invalid",
        "authentication failed",
        "unauthenticated",
        "not logged in",
        "no credentials",
        "credentials were not found",
        "credential",
        "expired token",
        "token has expired",
        "http 401",
        "status: 401",
    ]) {
        return Some(HarnessIssueKind::DeadCredential);
    }
    if has(&[
        "tool call failed",
        "tool returned an error",
        "tool failed",
        "tool timed out",
        "returned no output",
        "empty tool result",
    ]) {
        return Some(HarnessIssueKind::ToolFailure);
    }
    // Provider-side failures: quota/rate-limit stops and provider
    // outages are environment, not work. (Live dogfood 2026-12-10:
    // a worker died three times on a 429 quota stop and the run
    // recorded no harness issue at all, because the bare
    // "provider_error" label matched nothing here.)
    if has(&[
        "provider_error",
        "provider_stop",
        "provider error",
        "resource_exhausted",
        "quota",
        "rate limit",
        "rate-limit",
        "http 429",
        "status: 429",
        "429 too many",
        "service unavailable",
        "provider unavailable",
        "overloaded",
    ]) {
        return Some(HarnessIssueKind::ProviderError);
    }
    None
}

/// True when a failure text is a provider quota stop — the one
/// provider failure an immediate retry cannot fix. Deliberately
/// narrower than [`classify_harness_issue`]'s provider-error
/// kind: a transient outage may clear between waves, an
/// exhausted quota will not. A bare per-minute rate limit stays
/// retryable; a *daily* allowance stop (the free tiers' binding
/// limit — Groq RPD/TPD, OpenRouter free-models-per-day) does
/// not clear between waves, so it escalates to `waiting_human`
/// instead of burning retries.
pub fn is_quota_stop(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("resource_exhausted")
        || t.contains("exceeded your current quota")
        || t.contains("quota exceeded")
        || t.contains("quota_exceeded")
        || t.contains("insufficient_quota")
        || t.contains("requests per day")
        || t.contains("tokens per day")
        || t.contains("free-models-per-day")
        || t.contains("daily limit")
        || t.contains("daily quota")
}

/// The persisted state of one autonomous run, written beside its
/// session file as `<session>.auto.json` after every transition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoState {
    pub version: u32,
    pub task: String,
    #[serde(default)]
    pub plan: Option<SwarmPlan>,
    #[serde(default)]
    pub tracks: Vec<TrackState>,
    /// The current round (1-based): one round is plan (round 1)
    /// or replan → build waves → one verification.
    pub round: usize,
    pub status: AutoStatus,
    /// The ask the run is stopped on, when `WaitingHuman`.
    #[serde(default)]
    pub ask: Option<AutoAsk>,
    /// Why the run stopped, in words (cap name, failure, …).
    #[serde(default)]
    pub stop_detail: Option<String>,
    /// Which cap stopped the run (`rounds` / `token budget` /
    /// `cost budget` / `wall clock`), when `CapStop`.
    #[serde(default)]
    pub cap: Option<String>,
    pub spent_tokens: u64,
    /// `None` once any agent run's cost was unknown.
    pub spent_cost: Option<f64>,
    #[serde(default)]
    pub verifications: Vec<VerifyRecord>,
    /// Planner assumptions, surfaced (never blocking in auto).
    #[serde(default)]
    pub assumptions: Vec<String>,
    /// Harness/environment problems the run hit (missing
    /// files, dead credentials, unreachable MCP servers, …),
    /// recorded as they were classified — see
    /// [`classify_harness_issue`].
    #[serde(default)]
    pub harness_issues: Vec<HarnessIssue>,
    /// What the planner learned exploring, distilled for workers
    /// (fenced plan JSON stripped, capped). Workers receive this
    /// instead of re-exploring the same files the planner read —
    /// re-exploration was the measured waste in the Dec 2026
    /// dogfood (planning took most of the run's tokens).
    #[serde(default)]
    pub planner_digest: Option<String>,
    /// Tokens spent by planner/replanner agents alone, so the
    /// planning share of a run is measured, not guessed.
    #[serde(default)]
    pub planner_tokens: u64,
    #[serde(default)]
    pub planner_cost: Option<f64>,
}

impl AutoState {
    pub fn new(task: &str) -> Self {
        AutoState {
            version: 1,
            task: task.to_string(),
            plan: None,
            tracks: Vec::new(),
            round: 1,
            status: AutoStatus::Running,
            ask: None,
            stop_detail: None,
            cap: None,
            spent_tokens: 0,
            spent_cost: Some(0.0),
            verifications: Vec::new(),
            assumptions: Vec::new(),
            harness_issues: Vec::new(),
            planner_digest: None,
            planner_tokens: 0,
            planner_cost: Some(0.0),
        }
    }

    /// The state file for a session file: `<session>.auto.json`.
    pub fn state_path_for(session: &Path) -> PathBuf {
        let mut name = session
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "session.jsonl".to_string());
        name.push_str(".auto.json");
        session.with_file_name(name)
    }

    /// Persist atomically (write-temp-then-rename, like the team
    /// roster): a killed run leaves the last whole state, never a
    /// torn file.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)
            .with_context(|| format!("writing auto state {}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("publishing auto state {}", path.display()))?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading auto state {}", path.display()))?;
        let state: AutoState = serde_json::from_str(&text)
            .with_context(|| format!("parsing auto state {}", path.display()))?;
        if state.version != 1 {
            return Err(anyhow!(
                "auto state {} has unsupported version {}",
                path.display(),
                state.version
            ));
        }
        Ok(state)
    }

    /// Adopt a plan: fresh track states, one per track. Declared
    /// human-only tracks are born `HumanBlocked` — no worker is
    /// ever spawned for them.
    pub fn set_plan(&mut self, plan: SwarmPlan) {
        self.tracks = plan
            .tracks
            .iter()
            .map(|t| {
                let mut ts = TrackState::fresh(&t.name);
                if t.human_only {
                    ts.status = TrackStatus::HumanBlocked;
                    ts.ask = Some(AutoAsk::HumanOnlyTrack {
                        track: t.name.clone(),
                        task: t.task.clone(),
                    });
                    ts.note = Some("declared human-only in the plan".to_string());
                }
                ts
            })
            .collect();
        self.plan = Some(plan);
    }

    pub fn track(&self, name: &str) -> Option<&TrackState> {
        self.tracks.iter().find(|t| t.name == name)
    }

    pub fn track_mut(&mut self, name: &str) -> Option<&mut TrackState> {
        self.tracks.iter_mut().find(|t| t.name == name)
    }

    /// Record planner spend both in the run total and in the
    /// planner-only counters (the planning share is a measured
    /// number in the state file, not an anecdote).
    pub fn record_planner_spend(&mut self, usage: &Usage, cost_usd: Option<f64>) {
        self.planner_tokens += usage.total();
        self.planner_cost = match (self.planner_cost, cost_usd) {
            (Some(acc), Some(c)) => Some(acc + c),
            _ => None,
        };
        self.record_spend(usage, cost_usd);
    }

    pub fn record_spend(&mut self, usage: &Usage, cost_usd: Option<f64>) {
        self.spent_tokens += usage.total();
        self.spent_cost = match (self.spent_cost, cost_usd) {
            (Some(acc), Some(c)) => Some(acc + c),
            _ => None,
        };
    }

    /// Record a harness/environment problem, deduplicated on
    /// (kind, track, detail): a worker retrying into the same
    /// broken environment records it once, however many
    /// attempts hit it.
    pub fn record_harness_issue(
        &mut self,
        kind: HarnessIssueKind,
        track: Option<&str>,
        detail: &str,
    ) {
        let detail = crate::looping::tail(detail.trim(), 300).replace('\n', " ");
        if detail.is_empty() {
            return;
        }
        let track = track.map(|s| s.to_string());
        if self
            .harness_issues
            .iter()
            .any(|i| i.kind == kind && i.track == track && i.detail == detail)
        {
            return;
        }
        self.harness_issues.push(HarnessIssue {
            kind,
            track,
            round: self.round,
            detail,
        });
    }

    fn done_set(&self) -> HashSet<String> {
        self.tracks
            .iter()
            .filter(|t| t.status == TrackStatus::Done)
            .map(|t| t.name.clone())
            .collect()
    }

    /// Names of tracks that may run now: pending, and every
    /// blocker done. (The plan's own frontier, over live state.)
    pub fn ready(&self) -> Vec<String> {
        let Some(plan) = &self.plan else {
            return Vec::new();
        };
        let done = self.done_set();
        plan.ready_indices(&done)
            .into_iter()
            .map(|i| plan.tracks[i].name.clone())
            .filter(|name| {
                self.track(name)
                    .map(|t| t.status == TrackStatus::Pending)
                    .unwrap_or(false)
            })
            .collect()
    }

    pub fn all_done(&self) -> bool {
        !self.tracks.is_empty() && self.tracks.iter().all(|t| t.status == TrackStatus::Done)
    }

    /// Pending tracks that can never run because at least one
    /// blocker is in a terminal non-done state (dropped,
    /// exhausted, human-blocked): (track, its unmet blockers).
    pub fn stranded(&self) -> Vec<(String, Vec<String>)> {
        let Some(plan) = &self.plan else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for t in &plan.tracks {
            let Some(ts) = self.track(&t.name) else {
                continue;
            };
            if ts.status != TrackStatus::Pending {
                continue;
            }
            let unmet: Vec<String> = t
                .blocked_by
                .iter()
                .filter(|b| match self.track(b) {
                    Some(bt) => matches!(
                        bt.status,
                        TrackStatus::Dropped | TrackStatus::Exhausted | TrackStatus::HumanBlocked
                    ),
                    None => true,
                })
                .cloned()
                .collect();
            if !unmet.is_empty() {
                out.push((t.name.clone(), unmet));
            }
        }
        out
    }

    // ------------------------------------------------ transitions

    pub fn complete_track(&mut self, name: &str, output: &str, note: Option<String>) {
        if let Some(ts) = self.track_mut(name) {
            ts.status = TrackStatus::Done;
            ts.last_stop = Some("completed".to_string());
            ts.last_output = cap_output(output);
            ts.note = note;
            ts.ask = None;
        }
    }

    /// Exhaust a track immediately, whatever its attempt count:
    /// for failures retrying cannot fix inside this run — a
    /// provider quota stop is the canonical case (the quota does
    /// not reset because a worker asked again seconds later, and
    /// each retry re-burns the exploration tokens). The human
    /// decides at resume, with the detail recorded.
    pub fn exhaust_track(&mut self, name: &str, stop_label: &str, output: &str) {
        if let Some(ts) = self.track_mut(name) {
            ts.attempts += 1;
            ts.last_stop = Some(stop_label.to_string());
            ts.last_output = cap_output(output);
            ts.status = TrackStatus::Exhausted;
        }
    }

    /// Record a failed attempt. Returns `true` when the track is
    /// now exhausted (its attempt budget is spent).
    pub fn fail_track(
        &mut self,
        name: &str,
        stop_label: &str,
        output: &str,
        max_attempts: usize,
    ) -> bool {
        match self.track_mut(name) {
            Some(ts) => {
                ts.attempts += 1;
                ts.last_stop = Some(stop_label.to_string());
                ts.last_output = cap_output(output);
                if ts.attempts >= max_attempts {
                    ts.status = TrackStatus::Exhausted;
                    true
                } else {
                    ts.status = TrackStatus::Pending;
                    false
                }
            }
            None => false,
        }
    }

    pub fn human_block_track(&mut self, name: &str, ask: AutoAsk, output: &str) {
        if let Some(ts) = self.track_mut(name) {
            ts.status = TrackStatus::HumanBlocked;
            ts.last_output = cap_output(output);
            ts.ask = Some(ask);
        }
    }

    /// The human answered at a resume: the track runs again with
    /// a fresh attempt count. Only a human resets attempts — the
    /// harness never forgives its own failures.
    pub fn reset_track(&mut self, name: &str) {
        if let Some(ts) = self.track_mut(name) {
            ts.status = TrackStatus::Pending;
            ts.attempts = 0;
            ts.ask = None;
            ts.note = Some("attempts reset by the human at resume".to_string());
        }
    }

    pub fn drop_track(&mut self, name: &str, note: &str) {
        if let Some(ts) = self.track_mut(name) {
            ts.status = TrackStatus::Dropped;
            ts.ask = None;
            ts.note = Some(note.to_string());
        }
    }

    /// Merge a replan's delta into the live plan: a track whose
    /// name already exists replaces that track's definition and
    /// returns it to pending (its attempt count is *preserved* —
    /// verification cannot loop a track forever); a new name is
    /// appended with a fresh state. The merged plan is validated
    /// as a whole; an invalid merge is an error and the caller
    /// falls back to a synthesized fix-up track.
    pub fn merge_delta(&mut self, delta: &SwarmPlan) -> Result<Vec<String>> {
        let Some(plan) = &mut self.plan else {
            return Err(anyhow!("cannot merge a replan before the first plan"));
        };
        let mut merged = plan.clone();
        let mut touched: Vec<String> = Vec::new();
        for dt in &delta.tracks {
            touched.push(dt.name.clone());
            if let Some(existing) = merged.tracks.iter_mut().find(|t| t.name == dt.name) {
                *existing = dt.clone();
            } else {
                merged.tracks.push(dt.clone());
            }
        }
        if delta.verifiers > 0 {
            merged.verifiers = delta.verifiers;
        }
        merged.validate()?;
        // Rebuild states for new tracks; reset replaced ones.
        let round = self.round;
        for dt in &delta.tracks {
            match self.track_mut(&dt.name) {
                Some(ts) => {
                    if dt.human_only {
                        ts.ask = Some(AutoAsk::HumanOnlyTrack {
                            track: dt.name.clone(),
                            task: dt.task.clone(),
                        });
                        ts.status = TrackStatus::HumanBlocked;
                    } else {
                        ts.ask = None;
                        ts.status = TrackStatus::Pending;
                    }
                    ts.note = Some(format!("replanned in round {round}"));
                }
                None => {
                    let mut ts = TrackState::fresh(&dt.name);
                    if dt.human_only {
                        ts.status = TrackStatus::HumanBlocked;
                        ts.ask = Some(AutoAsk::HumanOnlyTrack {
                            track: dt.name.clone(),
                            task: dt.task.clone(),
                        });
                    }
                    self.tracks.push(ts);
                }
            }
        }
        self.plan = Some(merged);
        Ok(touched)
    }
}

fn cap_output(text: &str) -> String {
    crate::looping::tail(text, LAST_OUTPUT_CAP)
}

/// Distill a planner reply into the digest workers receive:
/// fenced blocks (the plan JSON, assumptions JSON) stripped —
/// workers get those structured — prose kept, capped so the
/// digest itself cannot become the context problem it solves.
pub fn extract_planner_digest(text: &str, cap_chars: usize) -> Option<String> {
    let mut out = String::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            out.push_str(line);
            out.push('\n');
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= cap_chars {
        return Some(trimmed.to_string());
    }
    let cut: String = trimmed.chars().take(cap_chars).collect();
    Some(format!(
        "{}\n[planner digest truncated at {cap_chars} chars]",
        cut.trim_end()
    ))
}

/// The synthesized fix-up track used when a replan produces no
/// usable plan: the verification gaps themselves, as one track.
pub fn fixup_track(round: usize, task: &str, gaps: &str) -> Track {
    Track {
        name: format!("fixup-{round}"),
        task: format!(
            "Fix the gaps verification found in the task below. Do not redo work that is already done; close exactly these gaps.\n\nTASK:\n{task}\n\nGAPS:\n{gaps}"
        ),
        owned_files: Vec::new(),
        done_criteria: "the verification gaps are fixed".to_string(),
        blocked_by: Vec::new(),
        human_only: false,
    }
}

// ------------------------------------------------------------- decisions

/// What the driver should do next, decided from state alone.
/// The driver calls this only when no track is ready (the waves
/// have run dry): something is either finished, verifiable, or
/// stopped for a named reason.
#[derive(Debug, Clone, PartialEq)]
pub enum NextStep {
    /// Every track is done: run verification.
    Verify,
    /// Stop as `waiting_human` on this ask.
    WaitHuman(AutoAsk),
    /// Stop as `incomplete`: work was knowingly left undone.
    Incomplete(String),
    /// Stop as `failed`: no honest way forward.
    Failed(String),
}

pub fn next_step(state: &AutoState) -> NextStep {
    // A human-blocked track outranks everything: independent
    // branches have already finished (nothing is ready), so the
    // run stops on the blocked branch.
    for ts in &state.tracks {
        if ts.status == TrackStatus::HumanBlocked {
            if let Some(ask) = &ts.ask {
                return NextStep::WaitHuman(ask.clone());
            }
        }
    }
    if state.all_done() {
        return NextStep::Verify;
    }
    // An exhausted track with no alternative path is a human
    // decision, not a harness failure.
    for ts in &state.tracks {
        if ts.status == TrackStatus::Exhausted {
            return NextStep::WaitHuman(AutoAsk::DecisionNeeded {
                track: ts.name.clone(),
                failure: ts
                    .last_stop
                    .clone()
                    .unwrap_or_else(|| "worker did not complete".to_string()),
                attempts: ts.attempts,
            });
        }
    }
    let stranded = state.stranded();
    if !stranded.is_empty() {
        let names: Vec<String> = stranded
            .iter()
            .map(|(t, b)| format!("{t} (waiting on {})", b.join(", ")))
            .collect();
        return NextStep::Incomplete(format!(
            "track(s) stranded by work that will not be done: {}",
            names.join("; ")
        ));
    }
    NextStep::Failed(
        "no track is ready, none is waiting on a human, and not all are done — the plan cannot advance"
            .to_string(),
    )
}

// --------------------------------------------------------------- summary

/// Render the end-of-run summary (stdout): the final status with
/// its reason, what was done, what remains, the verification
/// record, and the spend. Mirrors `looping::render_summary`'s
/// shape.
pub fn render_summary(state: &AutoState, session_path: &Path) -> String {
    let mut out = String::new();
    let status_line = match state.status {
        AutoStatus::Complete => "COMPLETE — verification passed".to_string(),
        AutoStatus::WaitingHuman => "WAITING ON A HUMAN — task NOT complete".to_string(),
        AutoStatus::CapStop => format!(
            "STOPPED BY CAP ({}) — task NOT complete",
            state.cap.as_deref().unwrap_or("unknown")
        ),
        AutoStatus::Incomplete => "INCOMPLETE — task NOT complete".to_string(),
        AutoStatus::Failed => "FAILED — task NOT complete".to_string(),
        AutoStatus::Running => "STILL RUNNING".to_string(),
    };
    out.push_str(&format!("[oah] auto finished: {status_line}\n"));
    out.push_str(&format!("[oah]   task: {}\n", state.task));
    let done: Vec<&TrackState> = state
        .tracks
        .iter()
        .filter(|t| t.status == TrackStatus::Done)
        .collect();
    let remaining: Vec<&TrackState> = state
        .tracks
        .iter()
        .filter(|t| t.status != TrackStatus::Done)
        .collect();
    out.push_str(&format!(
        "[oah]   rounds: {} | tracks: {} done, {} not done | spend: {} tokens, {}\n",
        state.round,
        done.len(),
        remaining.len(),
        state.spent_tokens,
        match state.spent_cost {
            Some(v) => format!("${v:.4}"),
            None => "cost unknown".to_string(),
        }
    ));
    for v in &state.verifications {
        out.push_str(&format!(
            "[oah]   verify round {} ({}): {} — {}\n",
            v.round,
            v.source,
            if v.passed { "PASS" } else { "FAIL" },
            v.summary
        ));
    }
    for issue in &state.harness_issues {
        let track = issue
            .track
            .as_ref()
            .map(|t| format!(" [track {t}]"))
            .unwrap_or_default();
        out.push_str(&format!(
            "[oah]   harness issue ({}): {}{}\n",
            issue.kind.label(),
            issue.detail,
            track
        ));
    }
    for ts in &done {
        let note = ts
            .note
            .as_ref()
            .map(|n| format!(" [{n}]"))
            .unwrap_or_default();
        out.push_str(&format!("[oah]   done: {}{}\n", ts.name, note));
    }
    for ts in &remaining {
        let why = match ts.status {
            TrackStatus::Dropped => ts.note.clone().unwrap_or_else(|| "dropped".to_string()),
            TrackStatus::Exhausted => format!(
                "exhausted after {} attempt(s), last stop: {}",
                ts.attempts,
                ts.last_stop.as_deref().unwrap_or("unknown")
            ),
            TrackStatus::HumanBlocked => "waiting on a human".to_string(),
            _ => format!(
                "not finished (last stop: {})",
                ts.last_stop.as_deref().unwrap_or("not run")
            ),
        };
        out.push_str(&format!("[oah]   remaining: {} — {}\n", ts.name, why));
    }
    if let Some(detail) = &state.stop_detail {
        out.push_str(&format!("[oah]   stop: {detail}\n"));
    }
    if let Some(ask) = &state.ask {
        out.push_str(&format!("[oah]   waiting on you: {}\n", ask.describe()));
        out.push_str(&format!(
            "[oah]   resume: oah auto --resume {}\n",
            session_path.display()
        ));
    }
    out
}

// ------------------------------------------------------- issues view

/// One past auto run's recorded harness issues, with the
/// session they belong to — the row type of the `oah issues`
/// view ([`collect_harness_issues`]).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionIssues {
    /// The session file the state sits beside.
    pub session: PathBuf,
    /// The run's task text.
    pub task: String,
    pub issues: Vec<HarnessIssue>,
}

/// Scan a sessions directory for auto-run state files
/// (`<session>.auto.json`) and collect the ones that recorded
/// harness issues, newest state file first, at most `limit`
/// sessions. Unreadable or torn state files are skipped — this
/// is a read-only view over whatever past runs left behind, and
/// one corrupt file must not hide the rest.
pub fn collect_harness_issues(dir: &Path, limit: usize) -> Vec<SessionIssues> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().ends_with(".auto.json"))
                .unwrap_or(false)
        })
        .filter_map(|p| {
            let modified = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
            Some((modified, p))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = Vec::new();
    for (_, state_path) in files {
        if out.len() >= limit {
            break;
        }
        let Ok(state) = AutoState::load(&state_path) else {
            continue;
        };
        if state.harness_issues.is_empty() {
            continue;
        }
        // The session file is the state path with the `.auto.json`
        // suffix stripped (state_path_for appends it to the name).
        let session = PathBuf::from(
            state_path
                .to_string_lossy()
                .strip_suffix(".auto.json")
                .map(|s| s.to_string())
                .unwrap_or_else(|| state_path.to_string_lossy().to_string()),
        );
        out.push(SessionIssues {
            session,
            task: state.task.clone(),
            issues: state.harness_issues.clone(),
        });
    }
    out
}

/// Render the `oah issues` view: every recorded harness issue
/// grouped by session, newest first — kind, session, one-line
/// detail (plus track and round when known).
pub fn render_harness_issues(sessions: &[SessionIssues]) -> String {
    if sessions.is_empty() {
        return "no harness issues recorded in recent auto runs\n".to_string();
    }
    let total: usize = sessions.iter().map(|s| s.issues.len()).sum();
    let mut out = format!(
        "{} harness issue(s) across {} auto run(s), newest first:\n",
        total,
        sessions.len()
    );
    for s in sessions {
        out.push_str(&format!(
            "\n{}\n  task: {}\n",
            s.session.display(),
            s.task
        ));
        for issue in &s.issues {
            let track = issue
                .track
                .as_ref()
                .map(|t| format!(" [track {t}]"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  [{}] round {} — {}{}\n",
                issue.kind.label(),
                issue.round,
                issue.detail,
                track
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(name: &str, blocked_by: &[&str]) -> Track {
        Track {
            name: name.to_string(),
            task: format!("do {name}"),
            owned_files: Vec::new(),
            done_criteria: format!("{name} done"),
            blocked_by: blocked_by.iter().map(|s| s.to_string()).collect(),
            human_only: false,
        }
    }

    #[test]
    fn planner_digest_strips_plan_json_and_caps() {
        let text = "Findings: auth lives in src/auth.rs.\n\n```json\n{\"tracks\": []}\n```\nWorkers should reuse the session helper.";
        let digest = extract_planner_digest(text, 6000).unwrap();
        assert!(digest.contains("src/auth.rs"), "{digest}");
        assert!(!digest.contains("tracks"), "{digest}");
        assert!(digest.contains("session helper"), "{digest}");
        let long = "x".repeat(10_000);
        let capped = extract_planner_digest(&long, 100).unwrap();
        assert!(capped.contains("truncated at 100"), "{capped}");
        assert!(extract_planner_digest("```json\n{}\n```", 100).is_none());
        // Planner spend is measured separately from the run total.
        let mut s = AutoState::new("t");
        s.record_planner_spend(
            &Usage { input_tokens: 900, output_tokens: 100, cache_read_tokens: 0, cache_write_tokens: 0 },
            Some(0.02),
        );
        assert_eq!(s.planner_tokens, 1000);
        assert_eq!(s.spent_tokens, 1000);
        assert_eq!(s.planner_cost, Some(0.02));
    }

    fn plan(tracks: Vec<Track>) -> SwarmPlan {
        SwarmPlan {
            tracks,
            verifiers: 1,
        }
    }

    fn state_with(tracks: Vec<Track>) -> AutoState {
        let mut s = AutoState::new("the task");
        s.set_plan(plan(tracks));
        s
    }

    #[test]
    fn caps_fail_closed_on_zero() {
        assert!(AutoCaps::default().validate().is_ok());
        let caps = AutoCaps {
            max_rounds: 0,
            ..AutoCaps::default()
        };
        assert!(caps.validate().is_err());
        let caps = AutoCaps {
            max_track_attempts: 0,
            ..AutoCaps::default()
        };
        assert!(caps.validate().is_err());
        let caps = AutoCaps {
            max_wall_secs: Some(0),
            ..AutoCaps::default()
        };
        assert!(caps.validate().is_err());
    }

    #[test]
    fn ready_frontier_respects_blockers() {
        let s = state_with(vec![track("a", &[]), track("b", &["a"]), track("c", &[])]);
        let mut ready = s.ready();
        ready.sort();
        assert_eq!(ready, vec!["a".to_string(), "c".to_string()]);
        let mut s = s;
        s.complete_track("a", "did a", None);
        let mut ready = s.ready();
        ready.sort();
        assert_eq!(ready, vec!["b".to_string(), "c".to_string()]);
    }

    #[test]
    fn attempts_exhaust_at_the_cap() {
        let mut s = state_with(vec![track("a", &[])]);
        assert!(!s.fail_track("a", "max_steps", "out", 3));
        assert_eq!(s.track("a").unwrap().status, TrackStatus::Pending);
        assert!(!s.fail_track("a", "max_steps", "out", 3));
        assert!(s.fail_track("a", "provider_error", "out", 3));
        let ts = s.track("a").unwrap();
        assert_eq!(ts.status, TrackStatus::Exhausted);
        assert_eq!(ts.attempts, 3);
        // Exhausted with nothing else to do → a human decision.
        match next_step(&s) {
            NextStep::WaitHuman(AutoAsk::DecisionNeeded {
                track, attempts, ..
            }) => {
                assert_eq!(track, "a");
                assert_eq!(attempts, 3);
            }
            other => panic!("expected DecisionNeeded, got {other:?}"),
        }
    }

    #[test]
    fn human_blocked_outranks_exhausted() {
        let mut s = state_with(vec![track("a", &[]), track("b", &[])]);
        s.fail_track("a", "max_steps", "", 1);
        let block = HumanBlock {
            tool: "bash".to_string(),
            command: "gcloud x".to_string(),
            input: serde_json::json!({"command": "gcloud x"}),
            instructions: "gcloud auth login".to_string(),
            reason: "phrase".to_string(),
            detail: String::new(),
        };
        s.human_block_track(
            "b",
            AutoAsk::StepBlock {
                track: "b".to_string(),
                block,
            },
            "",
        );
        match next_step(&s) {
            NextStep::WaitHuman(AutoAsk::StepBlock { track, .. }) => {
                assert_eq!(track, "b")
            }
            other => panic!("expected the step block to win, got {other:?}"),
        }
    }

    #[test]
    fn all_done_goes_to_verify() {
        let mut s = state_with(vec![track("a", &[])]);
        s.complete_track("a", "ok", None);
        assert_eq!(next_step(&s), NextStep::Verify);
    }

    #[test]
    fn dropped_blocker_strands_dependents() {
        let mut s = state_with(vec![track("a", &[]), track("b", &["a"])]);
        s.drop_track("a", "dropped by the human");
        let stranded = s.stranded();
        assert_eq!(stranded.len(), 1);
        assert_eq!(stranded[0].0, "b");
        match next_step(&s) {
            NextStep::Incomplete(why) => assert!(why.contains("b"), "{why}"),
            other => panic!("expected Incomplete, got {other:?}"),
        }
    }

    #[test]
    fn human_only_tracks_are_born_blocked() {
        let mut t = track("paperwork", &[]);
        t.human_only = true;
        let s = state_with(vec![t, track("code", &[])]);
        let ts = s.track("paperwork").unwrap();
        assert_eq!(ts.status, TrackStatus::HumanBlocked);
        assert!(matches!(ts.ask, Some(AutoAsk::HumanOnlyTrack { .. })));
        // And they are never on the ready frontier.
        assert_eq!(s.ready(), vec!["code".to_string()]);
    }

    #[test]
    fn merge_delta_replaces_and_appends_preserving_attempts() {
        let mut s = state_with(vec![track("a", &[]), track("b", &["a"])]);
        s.fail_track("a", "max_steps", "partial", 3);
        s.complete_track("b", "done b", None);
        let delta = plan(vec![track("a", &[]), track("c", &["a"])]);
        let touched = s.merge_delta(&delta).unwrap();
        assert_eq!(touched, vec!["a".to_string(), "c".to_string()]);
        // a: replaced definition, back to pending, attempts kept.
        let a = s.track("a").unwrap();
        assert_eq!(a.status, TrackStatus::Pending);
        assert_eq!(a.attempts, 1);
        // b: untouched by the delta, stays done.
        assert_eq!(s.track("b").unwrap().status, TrackStatus::Done);
        // c: appended fresh; the plan validates as a whole.
        assert_eq!(s.track("c").unwrap().status, TrackStatus::Pending);
        assert_eq!(s.plan.as_ref().unwrap().tracks.len(), 3);
    }

    #[test]
    fn merge_delta_rejects_a_cycle() {
        let mut s = state_with(vec![track("a", &[])]);
        let delta = plan(vec![track("a", &["b"]), track("b", &["a"])]);
        assert!(s.merge_delta(&delta).is_err());
        // The live plan is untouched by the failed merge.
        assert_eq!(s.plan.as_ref().unwrap().tracks.len(), 1);
    }

    #[test]
    fn state_round_trips_through_disk() {
        let dir = std::env::temp_dir().join(format!("oah-auto-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = dir.join("sess.jsonl");
        let path = AutoState::state_path_for(&session);
        assert!(path.ends_with("sess.jsonl.auto.json"), "{}", path.display());
        let mut s = state_with(vec![track("a", &[])]);
        s.record_spend(
            &Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            Some(0.01),
        );
        s.save(&path).unwrap();
        let loaded = AutoState::load(&path).unwrap();
        assert_eq!(loaded.task, "the task");
        assert_eq!(loaded.spent_tokens, 15);
        assert_eq!(loaded.spent_cost, Some(0.01));
        assert_eq!(loaded.tracks.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unknown_cost_stays_unknown() {
        let mut s = AutoState::new("t");
        s.record_spend(
            &Usage {
                input_tokens: 1,
                output_tokens: 1,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            None,
        );
        assert_eq!(s.spent_cost, None);
    }

    #[test]
    fn summary_names_the_cap_and_the_ask() {
        let mut s = state_with(vec![track("a", &[])]);
        s.status = AutoStatus::CapStop;
        s.cap = Some("rounds".to_string());
        let text = render_summary(&s, Path::new("/tmp/sess.jsonl"));
        assert!(text.contains("STOPPED BY CAP (rounds)"), "{text}");
        assert!(text.contains("NOT complete"), "{text}");

        let mut s = state_with(vec![track("a", &[])]);
        s.status = AutoStatus::WaitingHuman;
        s.ask = Some(AutoAsk::DecisionNeeded {
            track: "a".to_string(),
            failure: "max_steps".to_string(),
            attempts: 3,
        });
        let text = render_summary(&s, Path::new("/tmp/sess.jsonl"));
        assert!(text.contains("WAITING ON A HUMAN"), "{text}");
        assert!(text.contains("oah auto --resume /tmp/sess.jsonl"), "{text}");
    }

    #[test]
    fn caps_model_note_states_real_limits_once() {
        let note = AutoCaps::default().model_note();
        assert!(note.contains("rounds ≤ 8"), "{note}");
        assert!(note.contains("3600s wall clock"), "{note}");
        // One statement of the limits, not a countdown.
        assert!(!note.contains("remaining"), "{note}");
    }

    #[test]
    fn classifier_names_the_environment_not_the_work() {
        use HarnessIssueKind as K;
        assert_eq!(
            classify_harness_issue("mcp server 'docs' failed to connect: connection refused"),
            Some(K::McpUnreachable)
        );
        assert_eq!(
            classify_harness_issue("read failed: No such file or directory (os error 2)"),
            Some(K::MissingFile)
        );
        assert_eq!(
            classify_harness_issue("provider returned http 401: invalid api key"),
            Some(K::DeadCredential)
        );
        assert_eq!(
            classify_harness_issue("the bash tool timed out twice"),
            Some(K::ToolFailure)
        );
        // Quota/provider stops are environment, not work — the
        // bare stop label alone must classify, and so must the
        // provider's own words.
        assert_eq!(classify_harness_issue("provider_error"), Some(K::ProviderError));
        assert_eq!(
            classify_harness_issue(
                "Gemini API error 429 RESOURCE_EXHAUSTED: quota exceeded for this model"
            ),
            Some(K::ProviderError)
        );
        // A plain task failure is not a harness problem.
        assert_eq!(
            classify_harness_issue("check 'tests' failed: 3 assertions did not hold"),
            None
        );
        assert_eq!(classify_harness_issue("the worker ran out of steps"), None);
    }

    #[test]
    fn quota_stop_is_narrower_than_provider_error() {
        assert!(is_quota_stop(
            "Gemini API returned 429 Too Many Requests: RESOURCE_EXHAUSTED — You exceeded your current quota"
        ));
        assert!(is_quota_stop("quota exceeded for this model"));
        // A transient outage may clear between waves: retryable.
        assert!(!is_quota_stop("provider unavailable: 503 high demand"));
        assert!(!is_quota_stop("rate limit: slow down"));
    }

    #[test]
    fn free_tier_daily_429_bodies_are_quota_stops() {
        // The exact shape the OpenAI-compatible adapter surfaces:
        // "OpenAI-style API returned {status}: {body}" — status and
        // provider detail both present, so classification has the
        // provider's own words to work with.
        let groq_daily = "OpenAI-style API returned 429 Too Many Requests: \
            {\"error\":{\"message\":\"Rate limit reached for model \
            `openai/gpt-oss-120b` in organization `org_x` service tier \
            `on_demand` on requests per day (RPD): Limit 1000, Used 1000. \
            Please try again in 12m0s.\",\"type\":\"requests\",\
            \"code\":\"rate_limit_exceeded\"}}";
        assert!(is_quota_stop(groq_daily));
        assert_eq!(
            classify_harness_issue(groq_daily),
            Some(HarnessIssueKind::ProviderError)
        );
        let openrouter_daily = "OpenAI-style API returned 429 Too Many Requests: \
            {\"error\":{\"message\":\"Rate limit exceeded: \
            free-models-per-day. Add 10 credits to unlock 1000 free \
            model requests per day\",\"code\":429}}";
        assert!(is_quota_stop(openrouter_daily));
        assert_eq!(
            classify_harness_issue(openrouter_daily),
            Some(HarnessIssueKind::ProviderError)
        );
        // A per-minute limit is transient: provider error, but a
        // retry may clear it, so it is NOT a quota stop.
        let groq_minute = "OpenAI-style API returned 429 Too Many Requests: \
            {\"error\":{\"message\":\"Rate limit reached for model \
            `openai/gpt-oss-120b` on tokens per minute (TPM): Limit 8000, \
            Used 7500. Please try again in 3.75s.\",\"type\":\"tokens\",\
            \"code\":\"rate_limit_exceeded\"}}";
        assert!(!is_quota_stop(groq_minute));
        assert_eq!(
            classify_harness_issue(groq_minute),
            Some(HarnessIssueKind::ProviderError)
        );
    }

    #[test]
    fn harness_issues_dedupe_and_reach_the_summary() {
        let mut s = state_with(vec![track("a", &[])]);
        s.record_harness_issue(
            HarnessIssueKind::MissingFile,
            Some("a"),
            "read failed: No such file or directory",
        );
        // The same problem hit by a retry records once.
        s.record_harness_issue(
            HarnessIssueKind::MissingFile,
            Some("a"),
            "read failed: No such file or directory",
        );
        s.record_harness_issue(
            HarnessIssueKind::DeadCredential,
            Some("a"),
            "provider returned http 401",
        );
        assert_eq!(s.harness_issues.len(), 2);
        assert_eq!(s.harness_issues[0].round, 1);
        let text = render_summary(&s, Path::new("/tmp/sess.jsonl"));
        assert!(text.contains("harness issue (missing file)"), "{text}");
        assert!(text.contains("[track a]"), "{text}");
        // And they persist with the state.
        let dir = std::env::temp_dir().join(format!("oah-auto-issues-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = AutoState::state_path_for(&dir.join("sess.jsonl"));
        s.save(&path).unwrap();
        let loaded = AutoState::load(&path).unwrap();
        assert_eq!(loaded.harness_issues.len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn issues_view_collects_only_runs_with_issues() {
        let dir = std::env::temp_dir().join(format!("oah-issues-view-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // A clean run: no issues, must not appear.
        let clean = state_with(vec![track("a", &[])]);
        clean
            .save(&AutoState::state_path_for(&dir.join("clean.jsonl")))
            .unwrap();

        // A run with an issue.
        let mut hit = state_with(vec![track("b", &[])]);
        hit.record_harness_issue(
            HarnessIssueKind::DeadCredential,
            Some("b"),
            "provider returned http 401",
        );
        hit.save(&AutoState::state_path_for(&dir.join("hit.jsonl")))
            .unwrap();

        // A torn state file: skipped, not fatal.
        std::fs::write(dir.join("torn.jsonl.auto.json"), "{not json").unwrap();
        // An unrelated file: ignored.
        std::fs::write(dir.join("notes.txt"), "hello").unwrap();

        let found = collect_harness_issues(&dir, 10);
        assert_eq!(found.len(), 1, "found: {found:?}");
        assert_eq!(found[0].session, dir.join("hit.jsonl"));
        assert_eq!(found[0].issues.len(), 1);
        assert_eq!(found[0].issues[0].kind, HarnessIssueKind::DeadCredential);

        let text = render_harness_issues(&found);
        assert!(text.contains("dead credential"), "{text}");
        assert!(text.contains("hit.jsonl"), "{text}");
        assert!(text.contains("provider returned http 401"), "{text}");
        assert!(text.contains("[track b]"), "{text}");

        // The limit binds, and an empty scan renders the plain line.
        assert!(collect_harness_issues(&dir, 0).is_empty());
        assert!(render_harness_issues(&[]).contains("no harness issues"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
