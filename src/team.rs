//! Agent teams: a persistent multi-agent runtime inside a run or
//! chat session.
//!
//! A [`Team`] belongs to one session. It holds named agents that
//! run as concurrent tokio tasks (cooperative async on one process
//! — the same honest concurrency model as the swarm fan-out, not
//! OS threads or separate processes), a mailbox per agent, a
//! shared blackboard, and a task board.
//!
//! - **Mailbox**: every message is persisted as one JSON line in
//!   the recipient's mailbox file in the team dir, recorded as a
//!   trace span and a delegation-log entry, then delivered live
//!   (tokio mpsc, picked up at the recipient's next step boundary)
//!   or queued for its next run. Kinds: `note` (fire-and-forget),
//!   `ask` (expects a reply, carries a correlation id), `follow_up`
//!   (new instruction), `stop`, and `reply` (an ask's answer).
//! - **Blackboard**: team-scoped named notes (key → text), last
//!   writer wins with writer + timestamp recorded, persisted as
//!   JSON in the team dir and mirrored as graph nodes (best
//!   effort). When an agent's run finishes, its final text is
//!   posted automatically under `result:<agent-name>`.
//! - **Task board**: the progress surface. Tasks have a title, an
//!   owner, a status (open / claimed / done / blocked) and an
//!   optional `blocked_by` name. A second claim on a claimed task
//!   is refused and recorded.
//!
//! Everything here is synchronous bookkeeping over `std` mutexes
//! (never held across an await); the agent-running half lives in
//! `agent.rs` (`Agent::team_spawn`, `Agent::team_ask`,
//! `Agent::launch_member`), which owns building member agents from
//! a template agent.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::economics::{DelegationEntry, DelegationLog, SpendEntry};
use crate::graph::{Graph, Node, NodeType};
use crate::trace::Span;
use crate::types::{Message, Usage};

/// Runtime settings from `[team]` in `oah.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamSettings {
    pub enabled: bool,
    /// Hard cap on registered agents per team (spawn refuses past
    /// this, honestly).
    pub max_agents: usize,
    /// Cumulative token budget per team agent, across all of its
    /// runs. `None` = each run is bounded by the run's own budget
    /// values, exactly like a `task` subagent.
    pub default_agent_budget_tokens: Option<u64>,
    /// Git worktree isolation: when true (the default) and the
    /// run is inside a git repository, each agent works in its
    /// own worktree on its own branch. Outside a repository (or
    /// when creation fails) the agent shares the run's directory
    /// and the record says so — isolation is never faked.
    pub worktrees: bool,
}

impl Default for TeamSettings {
    fn default() -> Self {
        TeamSettings {
            enabled: false,
            max_agents: 8,
            default_agent_budget_tokens: None,
            worktrees: true,
        }
    }
}

/// Lifecycle state of one team agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// Registered; its first run has not started executing.
    Starting,
    /// A run is executing now.
    Running,
    /// The last run completed; the agent is idle and resumable.
    WaitingInput,
    /// The last run ended on a non-completed stop (budget, step
    /// cap, circuit breaker). Resumable only if budget remains.
    Done,
    /// The last run errored (provider error or a failed run).
    Failed,
    /// Stopped by a stop message or the user. Terminal.
    Stopped,
}

impl AgentState {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentState::Starting => "starting",
            AgentState::Running => "running",
            AgentState::WaitingInput => "waiting_input",
            AgentState::Done => "done",
            AgentState::Failed => "failed",
            AgentState::Stopped => "stopped",
        }
    }
}

/// Mailbox message kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    /// Fire-and-forget information.
    Note,
    /// A question; expects a reply routed back to the sender.
    Ask,
    /// A new instruction appended to the agent's work.
    FollowUp,
    /// Stop at the next step boundary.
    Stop,
    /// The answer to an `ask` (carries the ask's correlation id).
    Reply,
}

impl MessageKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            MessageKind::Note => "note",
            MessageKind::Ask => "ask",
            MessageKind::FollowUp => "follow_up",
            MessageKind::Stop => "stop",
            MessageKind::Reply => "reply",
        }
    }

    pub fn parse(s: &str) -> Result<MessageKind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "note" => Ok(MessageKind::Note),
            "ask" => Ok(MessageKind::Ask),
            "follow_up" | "followup" | "follow-up" => Ok(MessageKind::FollowUp),
            "stop" => Ok(MessageKind::Stop),
            "reply" => Ok(MessageKind::Reply),
            other => Err(anyhow!(
                "unknown message kind '{other}' (use note, ask, follow_up, or stop)"
            )),
        }
    }
}

/// One mailbox message. Persisted as one JSON line in the
/// recipient's mailbox file; the same record is what travels over
/// the live channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamMessage {
    pub id: String,
    pub from: String,
    pub to: String,
    pub kind: MessageKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    pub at: f64,
}

impl TeamMessage {
    pub fn new(from: &str, to: &str, kind: MessageKind, text: impl Into<String>) -> Self {
        TeamMessage {
            id: uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
            from: from.to_string(),
            to: to.to_string(),
            kind,
            text: text.into(),
            correlation_id: None,
            at: now_ts(),
        }
    }

    /// Render the message as a user-turn for the recipient's
    /// conversation (the step-boundary delivery format).
    pub fn render(&self) -> String {
        match self.kind {
            MessageKind::Note => format!("[team note from {}] {}", self.from, self.text),
            MessageKind::FollowUp => {
                format!("[team follow-up from {}] {}", self.from, self.text)
            }
            MessageKind::Ask => format!(
                "[team question from {}] {}\n(Answer this question in your reply text; the reply is routed back to {}.)",
                self.from, self.text, self.from
            ),
            MessageKind::Reply => format!("[team reply from {}] {}", self.from, self.text),
            MessageKind::Stop => format!("[team stop from {}] {}", self.from, self.text),
        }
    }
}

/// How a delivered message reached its recipient.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The recipient is running; the message is in its live inbox
    /// and lands at its next step boundary.
    Live,
    /// The recipient is idle (or is the lead/user); the message is
    /// persisted and queued for its next run / the lead's next run.
    Queued,
}

/// Task-board status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardStatus {
    Open,
    Claimed,
    Done,
    Blocked,
}

impl BoardStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            BoardStatus::Open => "open",
            BoardStatus::Claimed => "claimed",
            BoardStatus::Done => "done",
            BoardStatus::Blocked => "blocked",
        }
    }
}

/// One task-board entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardTask {
    pub id: u64,
    pub title: String,
    #[serde(default)]
    pub owner: Option<String>,
    pub status: BoardStatus,
    /// Result note (on completion) or block reason.
    #[serde(default)]
    pub note: Option<String>,
    /// Optional free-form name of what this task waits on.
    #[serde(default)]
    pub blocked_by: Option<String>,
    /// Ids of other board tasks that must be Done before this
    /// one may be claimed (the frontier engine on the board:
    /// `board_claim` refuses while any listed blocker is not
    /// Done). Distinct from the free-form `blocked_by` note,
    /// which stays informational.
    #[serde(default)]
    pub blocked_by_list: Vec<u64>,
}

/// One blackboard note: the value plus who wrote it and when
/// (last writer wins; the record keeps the provenance).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlackboardEntry {
    pub value: String,
    pub writer: String,
    pub at: f64,
}

/// The serializable view of one agent — what `team.json` stores,
/// what `oah agents` prints, what status surfaces render.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSnapshot {
    pub name: String,
    pub role: String,
    pub provider: String,
    pub model: String,
    pub state: AgentState,
    pub detail: String,
    pub steps: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Cumulative cost, or `None` when any call's price was
    /// unknown — never a partial sum presented as a total.
    pub cost_usd: Option<f64>,
    pub budget_tokens: Option<u64>,
    pub last_activity: f64,
    pub activity: String,
    /// Preview of the agent's last final text (truncated).
    pub last_result: String,
    /// The agent's worktree branch (`oah-team/<name>`), when it
    /// is isolated in a git worktree.
    #[serde(default)]
    pub branch: Option<String>,
    /// The agent's worktree path, when isolated.
    #[serde(default)]
    pub worktree_path: Option<String>,
    /// The commit the agent's branch was created from.
    #[serde(default)]
    pub base_commit: Option<String>,
    /// Why the agent is NOT isolated, when worktrees are on but
    /// no worktree could be provided (not a git repository, or
    /// creation failed). Empty when isolated or worktrees off.
    #[serde(default)]
    pub worktree_note: String,
    /// After a run: branch + commits + diff stat summary for the
    /// agent's worktree (see `worktree::WorktreeStatus::summary`).
    #[serde(default)]
    pub work_summary: Option<String>,
    /// The three-pillars provisioning record assembled at spawn
    /// (access / knowledge / tools). `None` for agents registered
    /// before provisioning existed.
    #[serde(default)]
    pub provisioning: Option<Provisioning>,
}

/// One recalled memory handed to an agent at spawn: the record
/// id plus a one-line title (the summary's first line).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRef {
    pub id: String,
    pub title: String,
}

/// Three-pillars provisioning, ACCESS section: what the agent is
/// allowed to touch — its effective tool allowlist, the
/// human-only subjects in force for it, where its tools root
/// (its own worktree, or the shared directory), and its budgets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessProvision {
    /// The tool names the agent is actually offered (after
    /// role/config/team rules) — its allowlist.
    pub tools_allowed: Vec<String>,
    /// The human-only patterns in force for this agent. Actions
    /// matching these are never executed for it autonomously.
    pub human_only: Vec<String>,
    /// The directory the agent's tools root in: its worktree when
    /// isolated, otherwise the run's shared working directory.
    pub workspace: String,
    /// True when `workspace` is the agent's own git worktree.
    pub isolated: bool,
    #[serde(default)]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    /// Cumulative token budget across the agent's runs, when one
    /// binds it.
    #[serde(default)]
    pub token_budget: Option<u64>,
    /// Per-run step cap.
    pub max_steps: usize,
}

/// Three-pillars provisioning, KNOWLEDGE section: what the agent
/// was handed to know — the memory recall results for its spawn
/// task, the blackboard keys visible at spawn, and the skills
/// available to it. An empty recall is recorded as an explicit
/// empty list; the section is never omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeProvision {
    pub memories: Vec<MemoryRef>,
    pub blackboard_keys: Vec<String>,
    pub skills: Vec<String>,
}

/// Three-pillars provisioning, TOOLS section: the agent's final
/// tool list by name, split by origin (built-in / MCP / harness
/// loop tools), with counts. `skill_tool` records whether the
/// on-demand `skill` tool is among them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsProvision {
    pub names: Vec<String>,
    pub builtin_count: usize,
    pub mcp_count: usize,
    pub harness_count: usize,
    pub skill_tool: bool,
}

/// The three-pillars provisioning record assembled when a team
/// agent spawns (the Anthropic-talk rule made explicit: an agent
/// needs access, knowledge, and tools — so the harness writes
/// down exactly what each agent got). Stored on the agent's
/// persisted record, emitted as a `team_provision` trace event,
/// and rendered compactly into the agent's own system prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provisioning {
    pub access: AccessProvision,
    pub knowledge: KnowledgeProvision,
    pub tools: ToolsProvision,
}

impl Provisioning {
    /// The compact rendering injected into the member's system
    /// prompt at spawn: bounded (truncation is marked, via
    /// [`preview`]), so the agent can see its own scope, branch,
    /// and handed knowledge without the record eating its context.
    pub fn render_compact(&self, max_chars: usize) -> String {
        let a = &self.access;
        let workspace = if a.isolated {
            match &a.branch {
                Some(b) => format!("own git worktree {} (branch {b})", a.workspace),
                None => format!("own git worktree {}", a.workspace),
            }
        } else {
            format!("shared directory {}", a.workspace)
        };
        let budget = match a.token_budget {
            Some(b) => format!("{b} tokens cumulative"),
            None => "no cumulative token cap".to_string(),
        };
        let memories = if self.knowledge.memories.is_empty() {
            "none recalled for this task".to_string()
        } else {
            self.knowledge
                .memories
                .iter()
                .map(|m| format!("[{}] {}", m.id, m.title))
                .collect::<Vec<_>>()
                .join("; ")
        };
        let bb = if self.knowledge.blackboard_keys.is_empty() {
            "empty".to_string()
        } else {
            self.knowledge.blackboard_keys.join(", ")
        };
        let skills = if self.knowledge.skills.is_empty() {
            "none".to_string()
        } else {
            self.knowledge.skills.join(", ")
        };
        let full = format!(
            "[provisioning — what you were given at spawn]\n\
             access: tools you may use: {} ({} total). Human-only actions (never yours to run; they need a human): {}. Workspace: {workspace}. Budgets: {budget}, {} steps per run.\n\
             knowledge: recalled memories: {memories}. Blackboard keys at spawn: {bb}. Skills available to load: {skills}.\n\
             tools: {} total — {} built-in, {} MCP, {} harness (task/team/context){}.",
            a.tools_allowed.join(", "),
            a.tools_allowed.len(),
            if a.human_only.is_empty() {
                "none configured".to_string()
            } else {
                a.human_only.join(", ")
            },
            a.max_steps,
            self.tools.names.len(),
            self.tools.builtin_count,
            self.tools.mcp_count,
            self.tools.harness_count,
            if self.tools.skill_tool {
                ", plus the skill tool"
            } else {
                ""
            },
        );
        preview(&full, max_chars)
    }

    /// The full rendering for inspection surfaces (`oah agents
    /// --provision <name>`, chat `/agents <name>`): every list in
    /// full, under its pillar heading.
    pub fn render_full(&self) -> String {
        let a = &self.access;
        let mut out = String::from("ACCESS\n");
        out.push_str(&format!(
            "  tools allowed ({}): {}\n",
            a.tools_allowed.len(),
            a.tools_allowed.join(", ")
        ));
        out.push_str(&format!(
            "  human-only in force ({}): {}\n",
            a.human_only.len(),
            if a.human_only.is_empty() {
                "none configured".to_string()
            } else {
                a.human_only.join(", ")
            }
        ));
        out.push_str(&format!(
            "  workspace: {} ({})\n",
            a.workspace,
            if a.isolated {
                match &a.branch {
                    Some(b) => format!("own worktree, branch {b}"),
                    None => "own worktree".to_string(),
                }
            } else {
                "shared directory".to_string()
            }
        ));
        out.push_str(&format!(
            "  budgets: {}, {} steps per run\n",
            match a.token_budget {
                Some(b) => format!("{b} tokens cumulative"),
                None => "no cumulative token cap".to_string(),
            },
            a.max_steps
        ));
        out.push_str("KNOWLEDGE\n");
        if self.knowledge.memories.is_empty() {
            out.push_str("  recalled memories: none (recall returned nothing for the spawn task)\n");
        } else {
            out.push_str("  recalled memories:\n");
            for m in &self.knowledge.memories {
                out.push_str(&format!("    - [{}] {}\n", m.id, m.title));
            }
        }
        out.push_str(&format!(
            "  blackboard keys at spawn ({}): {}\n",
            self.knowledge.blackboard_keys.len(),
            if self.knowledge.blackboard_keys.is_empty() {
                "none".to_string()
            } else {
                self.knowledge.blackboard_keys.join(", ")
            }
        ));
        out.push_str(&format!(
            "  skills available ({}): {}\n",
            self.knowledge.skills.len(),
            if self.knowledge.skills.is_empty() {
                "none".to_string()
            } else {
                self.knowledge.skills.join(", ")
            }
        ));
        out.push_str("TOOLS\n");
        out.push_str(&format!(
            "  final tool list ({}): {}\n",
            self.tools.names.len(),
            self.tools.names.join(", ")
        ));
        out.push_str(&format!(
            "  counts: {} built-in, {} MCP, {} harness; skill tool: {}",
            self.tools.builtin_count,
            self.tools.mcp_count,
            self.tools.harness_count,
            if self.tools.skill_tool { "yes" } else { "no" }
        ));
        out
    }
}

/// What `oah agents` loads from a team dir.
#[derive(Debug, Clone)]
pub struct TeamFiles {
    pub session_id: String,
    pub agents: Vec<AgentSnapshot>,
    pub board: Vec<BoardTask>,
    pub blackboard: Vec<(String, BlackboardEntry)>,
}

struct PendingAsk {
    correlation_id: String,
    from: String,
}

struct AgentRecord {
    name: String,
    role: String,
    provider_id: String,
    model: String,
    state: AgentState,
    detail: String,
    steps: usize,
    usage: Usage,
    cost_usd: Option<f64>,
    budget_tokens: Option<u64>,
    last_activity: f64,
    activity: String,
    last_result: String,
    last_stop: Option<String>,
    running: bool,
    /// Set when a run has ended but its bookkeeping (final inbox
    /// drain + `finish_run`) is still in flight. Deliveries in
    /// this window must queue, never go into the finished run's
    /// channel — nobody would drain it, and an ask sent there
    /// would never be answered.
    finishing: bool,
    stop_requested: bool,
    sender: Option<tokio::sync::mpsc::Sender<TeamMessage>>,
    /// The agent's retained conversation, for resume runs.
    messages: Vec<Message>,
    /// The spawn task, consumed by the first run.
    first_task: Option<String>,
    /// Messages delivered while idle, consumed by the next run.
    queued: Vec<TeamMessage>,
    pending_asks: Vec<PendingAsk>,
    idle_notify: Arc<tokio::sync::Notify>,
    /// Git worktree isolation for this agent (see
    /// `Team::prepare_worktree`).
    worktree_path: Option<PathBuf>,
    branch: Option<String>,
    base_commit: Option<String>,
    worktree_note: String,
    work_summary: Option<String>,
    /// Three-pillars provisioning, assembled once at spawn (see
    /// `Provisioning`). Resumed runs reuse the spawn-time record.
    provisioning: Option<Provisioning>,
}

impl AgentRecord {
    fn snapshot(&self) -> AgentSnapshot {
        AgentSnapshot {
            name: self.name.clone(),
            role: self.role.clone(),
            provider: self.provider_id.clone(),
            model: self.model.clone(),
            state: self.state,
            detail: self.detail.clone(),
            steps: self.steps,
            input_tokens: self.usage.input_tokens,
            output_tokens: self.usage.output_tokens,
            cost_usd: self.cost_usd,
            budget_tokens: self.budget_tokens,
            last_activity: self.last_activity,
            activity: self.activity.clone(),
            last_result: self.last_result.clone(),
            branch: self.branch.clone(),
            worktree_path: self
                .worktree_path
                .as_ref()
                .map(|p| p.display().to_string()),
            base_commit: self.base_commit.clone(),
            worktree_note: self.worktree_note.clone(),
            work_summary: self.work_summary.clone(),
            provisioning: self.provisioning.clone(),
        }
    }
}

/// What a launch needs from the record, taken atomically.
pub struct RunSetup {
    pub receiver: tokio::sync::mpsc::Receiver<TeamMessage>,
    pub history: Vec<Message>,
    pub first_task: Option<String>,
    pub queued: Vec<TeamMessage>,
}

/// A session's agent team. All state sits behind `std` mutexes
/// with short critical sections; nothing here awaits while holding
/// a lock.
pub struct Team {
    pub session_id: String,
    pub dir: PathBuf,
    pub settings: TeamSettings,
    /// Depth of the lead agent; members run at `lead_depth + 1`.
    pub lead_depth: usize,
    /// The git repository root containing the run's working
    /// directory, when worktree
    /// isolation is on and the run is inside a repository.
    repo_root: Option<PathBuf>,
    agents: Mutex<HashMap<String, AgentRecord>>,
    order: Mutex<Vec<String>>,
    blackboard: Mutex<HashMap<String, BlackboardEntry>>,
    board: Mutex<Vec<BoardTask>>,
    board_next_id: Mutex<u64>,
    waiters: Mutex<HashMap<String, tokio::sync::oneshot::Sender<String>>>,
    lead_inbox: Mutex<Vec<TeamMessage>>,
    event_spans: Mutex<Vec<Span>>,
    pending_traces: Mutex<Vec<(String, crate::trace::Trace)>>,
    pending_entries: Mutex<Vec<SpendEntry>>,
    graph_dir: Option<PathBuf>,
    /// Serializes `persist_roster`: held across the snapshot AND
    /// the file write, so concurrent persists (lead + member
    /// runner tasks) publish in snapshot order and an older
    /// snapshot can never overwrite a newer roster file.
    roster_write_lock: Mutex<()>,
}

pub fn now_ts() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// The team dir for a session file: `<stem>.team/` beside it, so a
/// session's team state survives next to its transcript.
pub fn team_dir_for_session(session_path: &Path) -> PathBuf {
    let stem = session_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "session".to_string());
    let parent = session_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    parent.join(format!("{stem}.team"))
}

/// Agent names become file names (mailbox + child session), so
/// they are kept to a safe alphabet. `lead` and `user` are reserved
/// (they name the built-in senders/recipients).
pub fn validate_agent_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        return Err(anyhow!("agent name must be 1–64 characters"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(anyhow!(
            "agent name '{name}' may only contain letters, digits, '-' and '_'"
        ));
    }
    if name == "lead" || name == "user" {
        return Err(anyhow!("agent name '{name}' is reserved"));
    }
    Ok(())
}

impl Team {
    /// Create (or reopen) the team for a session. Existing
    /// blackboard/board files in the dir are loaded, so a resumed
    /// session keeps its shared context.
    pub fn create(
        session_id: impl Into<String>,
        dir: PathBuf,
        settings: TeamSettings,
        lead_depth: usize,
        graph_dir: Option<PathBuf>,
        cwd: PathBuf,
    ) -> Result<Arc<Team>> {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating team dir {}", dir.display()))?;
        let mut blackboard = HashMap::new();
        let bb_path = dir.join("blackboard.json");
        if bb_path.exists() {
            if let Ok(text) = std::fs::read_to_string(&bb_path) {
                if let Ok(map) = serde_json::from_str::<HashMap<String, BlackboardEntry>>(&text) {
                    blackboard = map;
                }
            }
        }
        let mut board = Vec::new();
        let mut next_id = 1u64;
        let board_path = dir.join("board.json");
        if board_path.exists() {
            if let Ok(text) = std::fs::read_to_string(&board_path) {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    if let Some(tasks) = v.get("tasks") {
                        if let Ok(tasks) = serde_json::from_value::<Vec<BoardTask>>(tasks.clone())
                        {
                            next_id = tasks.iter().map(|t| t.id).max().unwrap_or(0) + 1;
                            board = tasks;
                        }
                    }
                    if let Some(n) = v.get("next_id").and_then(|n| n.as_u64()) {
                        next_id = next_id.max(n);
                    }
                }
            }
        }
        // Worktree isolation is available only when the run's
        // working directory is inside a git repository; that is
        // decided once, here, and every spawn consults it.
        let repo_root = if settings.worktrees {
            crate::worktree::repo_root(&cwd)
        } else {
            None
        };
        let team = Arc::new(Team {
            session_id: session_id.into(),
            dir,
            settings,
            lead_depth,
            repo_root,
            agents: Mutex::new(HashMap::new()),
            order: Mutex::new(Vec::new()),
            blackboard: Mutex::new(blackboard),
            board: Mutex::new(board),
            board_next_id: Mutex::new(next_id),
            waiters: Mutex::new(HashMap::new()),
            lead_inbox: Mutex::new(Vec::new()),
            event_spans: Mutex::new(Vec::new()),
            pending_traces: Mutex::new(Vec::new()),
            pending_entries: Mutex::new(Vec::new()),
            graph_dir,
            roster_write_lock: Mutex::new(()),
        });
        team.persist_roster();
        Ok(team)
    }

    pub fn mailbox_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("mailbox-{name}.jsonl"))
    }

    pub fn session_file_for(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.session.jsonl"))
    }

    pub fn agent_names(&self) -> Vec<String> {
        self.order.lock().unwrap().clone()
    }

    pub fn agent_count(&self) -> usize {
        self.order.lock().unwrap().len()
    }

    pub fn snapshot(&self, name: &str) -> Option<AgentSnapshot> {
        self.agents.lock().unwrap().get(name).map(|r| r.snapshot())
    }

    pub fn snapshots(&self) -> Vec<AgentSnapshot> {
        let order = self.order.lock().unwrap().clone();
        let agents = self.agents.lock().unwrap();
        order
            .iter()
            .filter_map(|n| agents.get(n).map(|r| r.snapshot()))
            .collect()
    }

    /// Mark a run as finishing: its loop has ended, and the
    /// runner is about to drain the inbox one last time and call
    /// `finish_run`/`fail_run`. From this point `deliver` queues
    /// instead of sending live, so no message can be lost in the
    /// finished run's channel.
    pub fn begin_finish(&self, name: &str) {
        let mut agents = self.agents.lock().unwrap();
        if let Some(r) = agents.get_mut(name) {
            r.finishing = true;
        }
    }

    /// Whether an ask with this correlation id is sitting in the
    /// agent's idle queue (delivered while it was finishing or
    /// idle, not yet consumed by a run).
    pub fn has_queued_ask(&self, name: &str, correlation_id: &str) -> bool {
        let agents = self.agents.lock().unwrap();
        match agents.get(name) {
            Some(r) => r.queued.iter().any(|m| {
                m.kind == MessageKind::Ask
                    && m.correlation_id.as_deref() == Some(correlation_id)
            }),
            None => false,
        }
    }

    pub fn is_running(&self, name: &str) -> bool {
        self.agents
            .lock()
            .unwrap()
            .get(name)
            .map(|r| r.running)
            .unwrap_or(false)
    }

    /// Cumulative tokens spent by the whole team (for the spawn
    /// budget check).
    pub fn total_tokens(&self) -> u64 {
        self.agents
            .lock()
            .unwrap()
            .values()
            .map(|r| r.usage.total())
            .sum()
    }

    /// The spawn budget rule: when the lead run has a token
    /// budget, the team's spend counts against it — a spawn is
    /// refused when the team is already at the budget, or when a
    /// fresh agent's configured budget would push the team over.
    pub fn check_spawn_budget(&self, lead_token_budget: Option<u64>) -> Result<()> {
        if let Some(tb) = lead_token_budget {
            let spent = self.total_tokens();
            if spent >= tb {
                return Err(anyhow!(
                    "team spawn refused: the team has already spent {spent} tokens, at or over the run token budget {tb}"
                ));
            }
            let want = self.settings.default_agent_budget_tokens.unwrap_or(0);
            if want > 0 && spent + want > tb {
                return Err(anyhow!(
                    "team spawn refused: team spend {spent} + a new agent's budget {want} would exceed the run token budget {tb}"
                ));
            }
        }
        Ok(())
    }

    /// Tokens this agent may still spend across future runs, or
    /// `None` when no cap binds it. `Some(0)` = exhausted: an ask
    /// or follow-up must fail honestly rather than resume it.
    pub fn remaining_budget(&self, name: &str) -> Option<u64> {
        let agents = self.agents.lock().unwrap();
        let r = agents.get(name)?;
        if let Some(cap) = r.budget_tokens {
            return Some(cap.saturating_sub(r.usage.total()));
        }
        if matches!(r.last_stop.as_deref(), Some("token_budget") | Some("cost_budget")) {
            return Some(0);
        }
        None
    }

    // ---------------- roster ----------------

    /// Register a new agent. Refuses duplicates and enforces the
    /// team size cap — both honestly, with the numbers in the
    /// message. The agent's first run is launched separately
    /// (`begin_run`), by the code that can build its `Agent`.
    pub fn register(
        &self,
        name: &str,
        role: &str,
        provider_id: &str,
        model: &str,
        budget_tokens: Option<u64>,
        first_task: &str,
    ) -> Result<()> {
        validate_agent_name(name)?;
        {
            let mut agents = self.agents.lock().unwrap();
            if agents.contains_key(name) {
                return Err(anyhow!("team already has an agent named '{name}'"));
            }
            if agents.len() >= self.settings.max_agents {
                return Err(anyhow!(
                    "team is full: max_agents = {} ({} agents registered); refusing to spawn '{name}'",
                    self.settings.max_agents,
                    agents.len()
                ));
            }
            agents.insert(
                name.to_string(),
                AgentRecord {
                    name: name.to_string(),
                    role: role.to_string(),
                    provider_id: provider_id.to_string(),
                    model: model.to_string(),
                    state: AgentState::Starting,
                    detail: String::new(),
                    steps: 0,
                    usage: Usage::default(),
                    cost_usd: Some(0.0),
                    budget_tokens,
                    last_activity: now_ts(),
                    activity: "spawned".to_string(),
                    last_result: String::new(),
                    last_stop: None,
                    running: false,
                    finishing: false,
                    stop_requested: false,
                    sender: None,
                    messages: Vec::new(),
                    first_task: Some(first_task.to_string()),
                    queued: Vec::new(),
                    pending_asks: Vec::new(),
                    idle_notify: Arc::new(tokio::sync::Notify::new()),
                    worktree_path: None,
                    branch: None,
                    base_commit: None,
                    worktree_note: String::new(),
                    work_summary: None,
                    provisioning: None,
                },
            );
        }
        self.order.lock().unwrap().push(name.to_string());
        self.record_event(
            "team_spawn",
            json!({
                "agent": name,
                "role": role,
                "provider": provider_id,
                "model": model,
                "task": first_task,
            }),
            Value::Null,
        );
        self.log_delegation(
            first_task,
            "team spawn",
            &format!("spawned agent '{name}'"),
            0,
            Some(0.0),
        );
        self.persist_roster();
        Ok(())
    }

    /// Prepare the agent's git worktree (spawn time): when
    /// worktree isolation is on and the run is inside a git
    /// repository, create `worktrees/<name>` on branch
    /// `oah-team/<name>` from HEAD and return its path. Every
    /// other outcome — isolation off, not a repository, creation
    /// failed — returns `None` (the agent shares the run's
    /// directory), and when isolation was requested but could not
    /// be provided, the reason is recorded on the agent's record
    /// and as a trace event: never pretend isolation exists when
    /// it doesn't.
    pub fn prepare_worktree(&self, name: &str) -> Option<PathBuf> {
        if !self.settings.worktrees {
            return None;
        }
        let Some(repo) = &self.repo_root else {
            self.set_worktree_note(
                name,
                "shared directory — the run is not inside a git repository, so no worktree isolation",
            );
            self.record_event(
                "team_worktree",
                json!({"agent": name, "isolated": false, "reason": "not a git repository"}),
                Value::Null,
            );
            return None;
        };
        let branch = format!("oah-team/{name}");
        let path = self.dir.join("worktrees").join(name);
        match crate::worktree::create(repo, &path, &branch) {
            Ok(info) => {
                {
                    let mut agents = self.agents.lock().unwrap();
                    if let Some(r) = agents.get_mut(name) {
                        r.worktree_path = Some(info.path.clone());
                        r.branch = Some(info.branch.clone());
                        r.base_commit = Some(info.base_commit.clone());
                        r.worktree_note = String::new();
                    }
                }
                self.record_event(
                    "team_worktree",
                    json!({
                        "agent": name,
                        "isolated": true,
                        "branch": info.branch,
                        "path": info.path.display().to_string(),
                        "base": info.base_commit,
                    }),
                    Value::Null,
                );
                self.persist_roster();
                Some(info.path)
            }
            Err(e) => {
                self.set_worktree_note(
                    name,
                    &format!("shared directory — worktree creation failed: {e}"),
                );
                self.record_event(
                    "team_worktree",
                    json!({"agent": name, "isolated": false, "reason": format!("{e}")}),
                    Value::Null,
                );
                None
            }
        }
    }

    fn set_worktree_note(&self, name: &str, note: &str) {
        let mut agents = self.agents.lock().unwrap();
        if let Some(r) = agents.get_mut(name) {
            r.worktree_note = note.to_string();
        }
    }

    /// The agent's worktree path, when it is isolated.
    pub fn worktree_path(&self, name: &str) -> Option<PathBuf> {
        let agents = self.agents.lock().unwrap();
        agents.get(name).and_then(|r| r.worktree_path.clone())
    }

    /// The agent's spawn task, while it is still unconsumed
    /// (provisioning assembly reads it before the first
    /// `begin_run` takes it). `None` afterwards, and for unknown
    /// agents.
    pub fn spawn_task(&self, name: &str) -> Option<String> {
        let agents = self.agents.lock().unwrap();
        agents.get(name).and_then(|r| r.first_task.clone())
    }

    /// The agent's stored provisioning record, when one was
    /// assembled at spawn.
    pub fn provisioning(&self, name: &str) -> Option<Provisioning> {
        let agents = self.agents.lock().unwrap();
        agents.get(name).and_then(|r| r.provisioning.clone())
    }

    /// Store the provisioning record assembled at spawn, emit it
    /// as a `team_provision` trace event (so the team's span in
    /// the lead's trace carries it), and persist the roster.
    pub fn set_provisioning(&self, name: &str, prov: Provisioning) {
        {
            let mut agents = self.agents.lock().unwrap();
            if let Some(r) = agents.get_mut(name) {
                r.provisioning = Some(prov.clone());
            }
        }
        self.record_event(
            "team_provision",
            json!({"agent": name}),
            serde_json::to_value(&prov).unwrap_or(Value::Null),
        );
        self.persist_roster();
    }

    /// Atomically claim the agent for a new run: creates its live
    /// inbox channel and takes the retained history, the spawn
    /// task (first run only), and any queued messages. `None` when
    /// the agent is unknown or already running.
    pub fn begin_run(&self, name: &str) -> Option<RunSetup> {
        let mut agents = self.agents.lock().unwrap();
        let r = agents.get_mut(name)?;
        if r.running {
            return None;
        }
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        r.sender = Some(tx);
        r.running = true;
        r.finishing = false;
        r.state = AgentState::Running;
        r.last_activity = now_ts();
        r.activity = "starting a run".to_string();
        Some(RunSetup {
            receiver: rx,
            history: r.messages.clone(),
            first_task: r.first_task.take(),
            queued: std::mem::take(&mut r.queued),
        })
    }

    /// Bookkeeping for a finished member run (called by the runner
    /// in `agent.rs`): cumulative spend, retained conversation,
    /// lifecycle state, the automatic blackboard result post, ask
    /// replies, and the trace/ledger hand-off for the lead's
    /// rollup.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_run(
        &self,
        name: &str,
        stop: &crate::agent::AgentStop,
        steps: usize,
        usage: &Usage,
        cost_usd: Option<f64>,
        final_text: &str,
        messages: Vec<Message>,
        entries: Vec<SpendEntry>,
        trace: crate::trace::Trace,
    ) {
        // Worktree outcome for this run: branch, commits, and a
        // diff stat against the base the worktree was created
        // from — recorded on the agent's status and appended to
        // its blackboard result, so the lead (and the user) can
        // see exactly what the agent's branch carries. The
        // harness never merges or pushes it.
        let work_summary = {
            let agents = self.agents.lock().unwrap();
            agents.get(name).and_then(|r| {
                match (&r.worktree_path, &r.branch, &r.base_commit) {
                    (Some(p), Some(b), Some(base)) => {
                        Some(crate::worktree::status(p, base).summary(b))
                    }
                    _ => None,
                }
            })
        };
        // Ordering matters: everything this run produced (the
        // blackboard post, its trace + spend entries, the trace
        // event) is committed BEFORE `running` is cleared, and ask
        // replies go out last of all. A waiter that observes the
        // agent idle — or an asker whose reply arrived — must
        // never find the run's outputs still missing.
        let (state, detail) = {
            let mut agents = self.agents.lock().unwrap();
            let Some(r) = agents.get_mut(name) else {
                return;
            };
            r.steps = steps;
            r.usage.add(usage);
            r.cost_usd = match (r.cost_usd, cost_usd) {
                (Some(acc), Some(c)) => Some(acc + c),
                _ => None,
            };
            r.messages = messages;
            r.last_stop = Some(stop.as_str().to_string());
            r.last_result = preview(final_text, 200);
            r.last_activity = now_ts();
            let state = if r.stop_requested {
                AgentState::Stopped
            } else {
                use crate::agent::AgentStop as S;
                match stop {
                    S::Completed => AgentState::WaitingInput,
                    S::Stopped => AgentState::Stopped,
                    S::ProviderError(_) | S::ProviderStop(_) => AgentState::Failed,
                    _ => AgentState::Done,
                }
            };
            r.state = state;
            if work_summary.is_some() {
                r.work_summary = work_summary.clone();
            }
            r.detail = if r.stop_requested {
                "stopped on request".to_string()
            } else {
                stop.as_str().to_string()
            };
            r.activity = format!("finished ({})", stop.as_str());
            (state, r.detail.clone())
        };
        // The agent's summary joins the shared context on its own.
        if !final_text.trim().is_empty() {
            let mut value = preview(final_text, 3500);
            if let Some(ws) = &work_summary {
                value.push_str(&format!("\n— worktree: {ws}"));
            }
            let _ = self.bb_write(name, &format!("result:{name}"), &value);
        }
        self.pending_traces
            .lock()
            .unwrap()
            .push((name.to_string(), trace));
        self.pending_entries.lock().unwrap().extend(entries);
        self.record_event(
            "team_agent_finished",
            json!({"agent": name, "stop": stop.as_str(), "steps": steps}),
            json!({"state": state.as_str(), "detail": detail}),
        );
        {
            let mut agents = self.agents.lock().unwrap();
            if let Some(r) = agents.get_mut(name) {
                r.running = false;
                r.finishing = false;
                r.sender = None;
            }
        }
        self.persist_roster();
        self.answer_asks(name, final_text, stop.as_str());
        self.notify_idle(name);
    }

    /// A member run that failed to execute at all (the runner
    /// returned `Err`): state Failed, pending asks answered with
    /// the honest failure, never silence.
    pub fn fail_run(&self, name: &str, error: &str) {
        // Same commit order as finish_run: state + event first,
        // `running` cleared after, ask replies last.
        {
            let mut agents = self.agents.lock().unwrap();
            let Some(r) = agents.get_mut(name) else {
                return;
            };
            r.state = AgentState::Failed;
            r.detail = error.to_string();
            r.last_stop = Some("failed".to_string());
            r.last_activity = now_ts();
            r.activity = "failed".to_string();
        }
        self.record_event(
            "team_agent_finished",
            json!({"agent": name, "stop": "failed"}),
            json!({"state": "failed", "detail": error}),
        );
        {
            let mut agents = self.agents.lock().unwrap();
            if let Some(r) = agents.get_mut(name) {
                r.running = false;
                r.finishing = false;
                r.sender = None;
            }
        }
        self.persist_roster();
        self.answer_asks(name, "", "failed");
        self.notify_idle(name);
    }

    /// Progress from inside a member's loop (step count + current
    /// activity one-liner) — the live status surface.
    pub fn set_progress(&self, name: &str, steps: usize, activity: &str) {
        let mut agents = self.agents.lock().unwrap();
        if let Some(r) = agents.get_mut(name) {
            r.steps = steps;
            r.activity = activity.to_string();
            r.last_activity = now_ts();
        }
    }

    fn notify_idle(&self, name: &str) {
        let notify = {
            let agents = self.agents.lock().unwrap();
            agents.get(name).map(|r| r.idle_notify.clone())
        };
        if let Some(n) = notify {
            n.notify_waiters();
        }
    }

    /// Wait until the named agent has no run in flight. Poll-based
    /// (20 ms) over the per-agent notify — simple and correct for a
    /// CLI wait path.
    pub async fn wait_idle(&self, name: &str) -> Option<AgentSnapshot> {
        loop {
            let snap = self.snapshot(name)?;
            if !self.is_running(name) {
                return Some(snap);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Wait until every agent is idle (used at the end of
    /// `oah run`, where member budgets bound the wait).
    pub async fn wait_all_idle(&self) {
        loop {
            let any_running = {
                let agents = self.agents.lock().unwrap();
                agents.values().any(|r| r.running)
            };
            if !any_running {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    // ---------------- mailbox ----------------

    /// Send a message: persist it to the recipient's mailbox file,
    /// record it (trace span + delegation log), then deliver live
    /// when the recipient is running, else queue it for its next
    /// run (or the lead's next run, for `lead`).
    pub fn deliver(&self, msg: TeamMessage) -> Result<Delivery> {
        // Persist first: the mailbox file is the durable record,
        // the channel is only the fast path.
        let path = self.mailbox_path(&msg.to);
        let line = serde_json::to_string(&msg)?;
        append_line(&path, &line)?;
        self.record_event(
            "team_message",
            json!({
                "from": msg.from,
                "to": msg.to,
                "kind": msg.kind.as_str(),
                "text": preview(&msg.text, 500),
                "correlation_id": msg.correlation_id,
            }),
            Value::Null,
        );
        self.log_delegation(
            &format!("{} to {}: {}", msg.kind.as_str(), msg.to, preview(&msg.text, 120)),
            "team message",
            "recorded",
            0,
            Some(0.0),
        );
        if msg.to == "lead" {
            self.lead_inbox.lock().unwrap().push(msg);
            return Ok(Delivery::Queued);
        }
        if msg.to == "user" {
            return Ok(Delivery::Queued);
        }
        let mut agents = self.agents.lock().unwrap();
        let Some(r) = agents.get_mut(&msg.to) else {
            return Err(anyhow!("no team agent named '{}'", msg.to));
        };
        if r.running && !r.finishing {
            if let Some(tx) = &r.sender {
                match tx.try_send(msg.clone()) {
                    Ok(()) => return Ok(Delivery::Live),
                    Err(_) => {
                        // Channel full or closed: fall through to
                        // the durable queue — never lose a message.
                        r.queued.push(msg);
                        return Ok(Delivery::Queued);
                    }
                }
            }
        }
        r.queued.push(msg);
        Ok(Delivery::Queued)
    }

    /// Messages addressed to the lead, drained at the lead's next
    /// run start.
    pub fn lead_inbox_drain(&self) -> Vec<TeamMessage> {
        std::mem::take(&mut *self.lead_inbox.lock().unwrap())
    }

    /// Register an ask's reply waiter; the returned receiver
    /// resolves when the target's current (or resumed) run ends.
    pub fn register_waiter(&self, correlation_id: &str) -> tokio::sync::oneshot::Receiver<String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.waiters
            .lock()
            .unwrap()
            .insert(correlation_id.to_string(), tx);
        rx
    }

    pub fn cancel_waiter(&self, correlation_id: &str) {
        self.waiters.lock().unwrap().remove(correlation_id);
    }

    /// Absorb messages that arrived while a run was finishing
    /// (after its last step boundary, so the loop never drained
    /// them): asks become pending asks — answered from the run's
    /// final text by `finish_run` — and everything else queues
    /// for the next run. No message is lost at the boundary.
    pub fn absorb_leftover(&self, name: &str, msgs: Vec<TeamMessage>) {
        let mut agents = self.agents.lock().unwrap();
        let Some(r) = agents.get_mut(name) else {
            return;
        };
        for m in msgs {
            match m.kind {
                MessageKind::Ask => {
                    if let Some(corr) = &m.correlation_id {
                        r.pending_asks.push(PendingAsk {
                            correlation_id: corr.clone(),
                            from: m.from.clone(),
                        });
                    }
                }
                MessageKind::Stop => {}
                _ => r.queued.push(m),
            }
        }
    }

    /// Called by the step-boundary drain when an `ask` lands in a
    /// member's conversation.
    pub fn add_pending_ask(&self, agent: &str, correlation_id: &str, from: &str) {
        let mut agents = self.agents.lock().unwrap();
        if let Some(r) = agents.get_mut(agent) {
            r.pending_asks.push(PendingAsk {
                correlation_id: correlation_id.to_string(),
                from: from.to_string(),
            });
        }
    }

    /// Answer every pending ask for `agent` with its run's final
    /// text (or an honest placeholder when the run produced none).
    /// Each reply is persisted to the asker's mailbox, completes
    /// the asker's waiter if one is registered, and is delivered
    /// live to a running asker.
    fn answer_asks(&self, agent: &str, final_text: &str, stop: &str) {
        let asks: Vec<PendingAsk> = {
            let mut agents = self.agents.lock().unwrap();
            match agents.get_mut(agent) {
                Some(r) => std::mem::take(&mut r.pending_asks),
                None => Vec::new(),
            }
        };
        if asks.is_empty() {
            return;
        }
        let reply_text = if final_text.trim().is_empty() {
            format!("(agent {agent} ended ({stop}) without an answer)")
        } else {
            final_text.to_string()
        };
        for ask in asks {
            let mut reply = TeamMessage::new(agent, &ask.from, MessageKind::Reply, reply_text.clone());
            reply.correlation_id = Some(ask.correlation_id.clone());
            let _ = append_line(
                &self.mailbox_path(&ask.from),
                &serde_json::to_string(&reply).unwrap_or_default(),
            );
            self.record_event(
                "team_reply",
                json!({
                    "from": agent,
                    "to": ask.from,
                    "correlation_id": ask.correlation_id,
                    "text": preview(&reply_text, 500),
                }),
                Value::Null,
            );
            if let Some(tx) = self.waiters.lock().unwrap().remove(&ask.correlation_id) {
                let _ = tx.send(reply_text.clone());
            }
            // A running asker also sees the reply in its own
            // conversation at its next step boundary.
            if ask.from != "lead" && ask.from != "user" {
                let mut agents = self.agents.lock().unwrap();
                if let Some(r) = agents.get_mut(&ask.from) {
                    if r.running {
                        if let Some(tx) = &r.sender {
                            if tx.try_send(reply.clone()).is_err() {
                                r.queued.push(reply);
                            }
                        }
                    } else {
                        r.queued.push(reply);
                    }
                }
            } else if ask.from == "lead" {
                self.lead_inbox.lock().unwrap().push(reply);
            }
        }
    }

    /// Ask an agent to stop. A running agent stops at its next
    /// step boundary; an idle agent is marked stopped at once (so
    /// it cannot be resumed). Returns a human description.
    pub fn request_stop(&self, from: &str, name: &str) -> Result<String> {
        let running = {
            let mut agents = self.agents.lock().unwrap();
            let Some(r) = agents.get_mut(name) else {
                return Err(anyhow!("no team agent named '{name}'"));
            };
            if r.state == AgentState::Stopped {
                return Ok(format!("agent '{name}' is already stopped"));
            }
            r.stop_requested = true;
            r.last_activity = now_ts();
            r.running
        };
        self.record_event(
            "team_stop",
            json!({"from": from, "agent": name}),
            Value::Null,
        );
        if running {
            let _ = self.deliver(TeamMessage::new(from, name, MessageKind::Stop, "stop requested"));
            Ok(format!(
                "stop sent to '{name}'; it stops at its next step boundary"
            ))
        } else {
            {
                let mut agents = self.agents.lock().unwrap();
                if let Some(r) = agents.get_mut(name) {
                    r.state = AgentState::Stopped;
                    r.detail = format!("stopped by {from}");
                    r.activity = "stopped".to_string();
                }
            }
            self.persist_roster();
            Ok(format!("agent '{name}' marked stopped"))
        }
    }

    /// Stop every agent (chat exit / session end).
    pub fn stop_all(&self, from: &str) {
        for name in self.agent_names() {
            let _ = self.request_stop(from, &name);
        }
    }

    // ---------------- blackboard ----------------

    /// Write a shared note. Last writer wins; writer + timestamp
    /// are recorded with the value. Persisted to `blackboard.json`
    /// and mirrored as a graph node (best effort).
    pub fn bb_write(&self, writer: &str, key: &str, value: &str) -> Result<()> {
        if key.trim().is_empty() {
            return Err(anyhow!("context key must not be empty"));
        }
        {
            let mut bb = self.blackboard.lock().unwrap();
            bb.insert(
                key.to_string(),
                BlackboardEntry {
                    value: value.to_string(),
                    writer: writer.to_string(),
                    at: now_ts(),
                },
            );
        }
        self.persist_blackboard();
        self.record_event(
            "team_context",
            json!({"action": "write", "key": key, "writer": writer}),
            Value::Null,
        );
        self.mirror_blackboard_to_graph(key, writer, value);
        Ok(())
    }

    pub fn bb_read(&self, key: &str) -> Option<BlackboardEntry> {
        self.blackboard.lock().unwrap().get(key).cloned()
    }

    pub fn bb_list(&self) -> Vec<(String, BlackboardEntry)> {
        let mut out: Vec<(String, BlackboardEntry)> = self
            .blackboard
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Compact digest: keys + the first line of each value,
    /// bounded — the digest is what goes into prompts, never the
    /// whole store.
    pub fn bb_digest(&self, max_keys: usize) -> String {
        let entries = self.bb_list();
        if entries.is_empty() {
            return "(blackboard is empty)".to_string();
        }
        let mut lines = Vec::new();
        for (k, e) in entries.iter().take(max_keys) {
            let first = e.value.lines().next().unwrap_or("");
            lines.push(format!("- {k} (by {}): {}", e.writer, preview(first, 120)));
        }
        if entries.len() > max_keys {
            lines.push(format!("… and {} more keys", entries.len() - max_keys));
        }
        lines.join("\n")
    }

    fn persist_blackboard(&self) {
        let bb = self.blackboard.lock().unwrap();
        if let Ok(text) = serde_json::to_string_pretty(&*bb) {
            let _ = std::fs::write(self.dir.join("blackboard.json"), text);
        }
    }

    fn mirror_blackboard_to_graph(&self, key: &str, writer: &str, value: &str) {
        let Some(dir) = &self.graph_dir else {
            return;
        };
        if let Ok(mut g) = Graph::open_at(dir) {
            let node = Node::new(
                format!("blackboard:{key}"),
                NodeType::Artifact,
                key.to_string(),
            )
            .with_attrs(json!({
                "writer": writer,
                "value_preview": preview(value, 200),
                "team_session": self.session_id,
            }));
            let _ = g.add_node(node);
        }
    }

    // ---------------- task board ----------------

    pub fn board_add(&self, actor: &str, title: &str, blocked_by: Option<&str>) -> Result<u64> {
        self.board_add_inner(actor, title, blocked_by, &[])
    }

    /// Add a task with frontier dependencies: `deps` are ids of
    /// board tasks that must be Done before this one may be
    /// claimed. Unknown ids are refused at add time — a
    /// dependency on a task that does not exist would block the
    /// frontier forever, silently.
    pub fn board_add_with_deps(
        &self,
        actor: &str,
        title: &str,
        deps: &[u64],
    ) -> Result<u64> {
        self.board_add_inner(actor, title, None, deps)
    }

    fn board_add_inner(
        &self,
        actor: &str,
        title: &str,
        blocked_by: Option<&str>,
        deps: &[u64],
    ) -> Result<u64> {
        if title.trim().is_empty() {
            return Err(anyhow!("board task title must not be empty"));
        }
        {
            let board = self.board.lock().unwrap();
            for dep in deps {
                if !board.iter().any(|t| t.id == *dep) {
                    return Err(anyhow!(
                        "board task dependency #{dep} does not exist — add blockers before the tasks they block"
                    ));
                }
            }
        }
        let id = {
            let mut next = self.board_next_id.lock().unwrap();
            let id = *next;
            *next += 1;
            id
        };
        self.board.lock().unwrap().push(BoardTask {
            id,
            title: title.to_string(),
            owner: None,
            status: BoardStatus::Open,
            note: None,
            blocked_by: blocked_by.map(|s| s.to_string()),
            blocked_by_list: deps.to_vec(),
        });
        self.record_event(
            "team_board",
            json!({"action": "add", "id": id, "title": title, "by": actor, "blocked_by_list": deps}),
            Value::Null,
        );
        self.persist_board();
        Ok(id)
    }

    /// Claim a task. A claim on a task already claimed by someone
    /// else is refused and recorded — two agents never silently
    /// own the same task. A claim is also refused while any task
    /// in the task's `blocked_by_list` is not Done (the frontier:
    /// only unblocked work may start).
    pub fn board_claim(&self, id: u64, name: &str) -> Result<()> {
        {
            let mut board = self.board.lock().unwrap();
            let unmet: Vec<u64> = match board.iter().find(|t| t.id == id) {
                Some(t) => t
                    .blocked_by_list
                    .iter()
                    .copied()
                    .filter(|dep| {
                        board
                            .iter()
                            .find(|t| t.id == *dep)
                            .map(|t| t.status != BoardStatus::Done)
                            .unwrap_or(true)
                    })
                    .collect(),
                None => return Err(anyhow!("no board task #{id}")),
            };
            if !unmet.is_empty() {
                let list = unmet
                    .iter()
                    .map(|d| format!("#{d}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                self.record_event(
                    "team_board",
                    json!({"action": "claim_refused_frontier", "id": id, "by": name, "waiting_on": unmet}),
                    Value::Null,
                );
                return Err(anyhow!(
                    "board task #{id} is blocked by unfinished task(s) {list} — the frontier runs unblocked work first"
                ));
            }
            let Some(t) = board.iter_mut().find(|t| t.id == id) else {
                return Err(anyhow!("no board task #{id}"));
            };
            match t.status {
                BoardStatus::Claimed => {
                    if t.owner.as_deref() == Some(name) {
                        return Ok(());
                    }
                    let owner = t.owner.clone().unwrap_or_default();
                    self.record_event(
                        "team_board",
                        json!({"action": "claim_refused", "id": id, "by": name, "owner": owner}),
                        Value::Null,
                    );
                    return Err(anyhow!(
                        "board task #{id} is already claimed by '{owner}'; the claim by '{name}' was refused"
                    ));
                }
                BoardStatus::Done => {
                    return Err(anyhow!("board task #{id} is already done"));
                }
                _ => {}
            }
            t.status = BoardStatus::Claimed;
            t.owner = Some(name.to_string());
        }
        self.record_event(
            "team_board",
            json!({"action": "claim", "id": id, "by": name}),
            Value::Null,
        );
        self.persist_board();
        Ok(())
    }

    pub fn board_complete(&self, id: u64, name: &str, note: &str) -> Result<()> {
        {
            let mut board = self.board.lock().unwrap();
            let Some(t) = board.iter_mut().find(|t| t.id == id) else {
                return Err(anyhow!("no board task #{id}"));
            };
            if t.status == BoardStatus::Done {
                return Err(anyhow!("board task #{id} is already done"));
            }
            t.status = BoardStatus::Done;
            if t.owner.is_none() {
                t.owner = Some(name.to_string());
            }
            t.note = Some(note.to_string());
        }
        self.record_event(
            "team_board",
            json!({"action": "complete", "id": id, "by": name, "note": preview(note, 300)}),
            Value::Null,
        );
        self.persist_board();
        Ok(())
    }

    pub fn board_block(&self, id: u64, name: &str, reason: &str) -> Result<()> {
        {
            let mut board = self.board.lock().unwrap();
            let Some(t) = board.iter_mut().find(|t| t.id == id) else {
                return Err(anyhow!("no board task #{id}"));
            };
            if t.status == BoardStatus::Done {
                return Err(anyhow!("board task #{id} is already done"));
            }
            t.status = BoardStatus::Blocked;
            if t.owner.is_none() {
                t.owner = Some(name.to_string());
            }
            t.note = Some(reason.to_string());
        }
        self.record_event(
            "team_board",
            json!({"action": "block", "id": id, "by": name, "reason": preview(reason, 300)}),
            Value::Null,
        );
        self.persist_board();
        Ok(())
    }

    pub fn board_list(&self) -> Vec<BoardTask> {
        self.board.lock().unwrap().clone()
    }

    fn persist_board(&self) {
        let board = self.board.lock().unwrap();
        let next = *self.board_next_id.lock().unwrap();
        let v = json!({"next_id": next, "tasks": *board});
        if let Ok(text) = serde_json::to_string_pretty(&v) {
            let _ = std::fs::write(self.dir.join("board.json"), text);
        }
    }

    // ---------------- trace / rollup collection ----------------

    /// Record a team event span for the lead's trace. Spans are
    /// drained by `collect_span` at the end of a lead run (or a
    /// chat turn), so the whole team conversation is auditable in
    /// the graded record.
    pub fn record_event(&self, name: &str, inputs: Value, outputs: Value) {
        let mut span = Span::new("other", name);
        span.inputs = inputs;
        span.outputs = outputs;
        self.event_spans.lock().unwrap().push(span);
    }

    /// Drain the pending team spans + finished agents' traces into
    /// one `team` span for the lead's trace. `None` when nothing
    /// happened since the last collection.
    pub fn collect_span(&self) -> Option<Span> {
        let events = std::mem::take(&mut *self.event_spans.lock().unwrap());
        let traces = std::mem::take(&mut *self.pending_traces.lock().unwrap());
        if events.is_empty() && traces.is_empty() {
            return None;
        }
        let mut span = Span::new("agent", "team");
        span.inputs = json!({
            "session": self.session_id,
            "agents": self.agent_names(),
        });
        span.children.extend(events);
        for (name, trace) in traces {
            let mut agent_span = Span::new("agent", &format!("team-agent:{name}"));
            agent_span.tokens_in = trace.spans.iter().map(|s| s.tokens_in).sum();
            agent_span.tokens_out = trace.spans.iter().map(|s| s.tokens_out).sum();
            agent_span.meta = json!({
                "model": trace.model,
                "status": trace.status,
                "task_id": trace.task_id,
            });
            agent_span.children = trace.spans;
            span.children.push(agent_span);
        }
        Some(span)
    }

    /// Drain finished agents' ledger entries (already stamped with
    /// the agent's name) for the by-agent rollup into the lead's
    /// ledger.
    pub fn collect_entries(&self) -> Vec<SpendEntry> {
        std::mem::take(&mut *self.pending_entries.lock().unwrap())
    }

    /// Trace meta summary for a run that used the team.
    pub fn meta_json(&self) -> Value {
        json!({
            "session": self.session_id,
            "agents": self.snapshots().iter().map(|s| json!({
                "name": s.name,
                "state": s.state.as_str(),
                "model": s.model,
                "tokens": s.input_tokens + s.output_tokens,
                "cost_usd": s.cost_usd,
            })).collect::<Vec<_>>(),
        })
    }

    // ---------------- rendering ----------------

    pub fn roster_text(&self) -> String {
        let mut out = render_roster(&self.session_id, &self.snapshots());
        let tasks = self.board_list();
        if !tasks.is_empty() {
            let count = |st: BoardStatus| tasks.iter().filter(|t| t.status == st).count();
            out.push_str(&format!(
                "\nboard: {} open, {} claimed, {} done, {} blocked",
                count(BoardStatus::Open),
                count(BoardStatus::Claimed),
                count(BoardStatus::Done),
                count(BoardStatus::Blocked)
            ));
        }
        let keys = self.bb_list().len();
        out.push_str(&format!("\nblackboard: {keys} key(s)"));
        out
    }

    pub fn board_text(&self) -> String {
        render_board(&self.board_list())
    }

    // ---------------- persistence ----------------

    fn persist_roster(&self) {
        // Hold the write lock across the snapshot and the write:
        // persists run concurrently (lead + member runners), and
        // without this an older snapshot whose write was delayed
        // could land after a newer one and silently drop agents
        // from the persisted roster. With the lock, writes publish
        // in snapshot order, and every mutation is followed by its
        // own persist, so the final file reflects every mutation.
        // The publish itself is write-temp-then-rename, so a
        // concurrent reader (`oah agents`) never sees a torn file.
        let _guard = self.roster_write_lock.lock().unwrap();
        let v = json!({
            "session_id": self.session_id,
            "created_at": now_ts(),
            "agents": self.snapshots(),
        });
        if let Ok(text) = serde_json::to_string_pretty(&v) {
            let tmp = self.dir.join("team.json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, self.dir.join("team.json"));
            }
        }
    }

    fn log_delegation(&self, task: &str, reason: &str, outcome: &str, tokens: u64, cost: Option<f64>) {
        if let Ok(log) = DelegationLog::open_default() {
            let _ = log.log(&DelegationEntry {
                task: task.to_string(),
                parent_task_id: self.session_id.clone(),
                depth: self.lead_depth + 1,
                tokens_spent: tokens,
                cost_usd: cost,
                reason: reason.to_string(),
                outcome: outcome.to_string(),
            });
        }
    }
}

/// Append one line to a file with a single write (the
/// delegation-log rule: concurrent appends must not interleave).
fn append_line(path: &Path, line: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    f.write_all(format!("{line}\n").as_bytes())?;
    Ok(())
}

/// Truncate for display/records, marking the cut honestly.
pub fn preview(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let kept: String = text.chars().take(max_chars).collect();
    format!("{kept}…")
}

/// Render a roster from snapshots (shared by the live team, the
/// chat `/agents` command, and the `oah agents` CLI).
pub fn render_roster(session_id: &str, agents: &[AgentSnapshot]) -> String {
    if agents.is_empty() {
        return format!("team roster (session {session_id}) — no agents");
    }
    let mut out = format!(
        "team roster (session {session_id}) — {} agent(s)",
        agents.len()
    );
    for a in agents {
        let cost = match a.cost_usd {
            Some(c) => format!("${c:.4}"),
            None => "cost unknown".to_string(),
        };
        out.push_str(&format!(
            "\n- {} [{}] {}/{} — role: {} — {} steps, {} tokens, {} — last: {}",
            a.name,
            a.state.as_str(),
            a.provider,
            a.model,
            if a.role.is_empty() { "team agent" } else { &a.role },
            a.steps,
            a.input_tokens + a.output_tokens,
            cost,
            if a.activity.is_empty() { "—" } else { &a.activity },
        ));
        if !a.last_result.is_empty() {
            out.push_str(&format!("\n  result: {}", preview(&a.last_result, 160)));
        }
        if let Some(b) = &a.branch {
            out.push_str(&format!("\n  branch: {b}"));
        }
        if let Some(ws) = &a.work_summary {
            out.push_str(&format!("\n  work: {ws}"));
        }
        if !a.worktree_note.is_empty() {
            out.push_str(&format!("\n  worktree: {}", a.worktree_note));
        }
    }
    out
}

/// Render the task board (shared by the live team and the CLI).
pub fn render_board(tasks: &[BoardTask]) -> String {
    if tasks.is_empty() {
        return "task board — no tasks".to_string();
    }
    let mut out = format!("task board — {} task(s)", tasks.len());
    for t in tasks {
        let mut line = format!("\n#{} [{}] {}", t.id, t.status.as_str(), t.title);
        if let Some(o) = &t.owner {
            line.push_str(&format!(" (@{o})"));
        }
        if let Some(b) = &t.blocked_by {
            line.push_str(&format!(" (blocked_by: {b})"));
        }
        if !t.blocked_by_list.is_empty() {
            let deps = t
                .blocked_by_list
                .iter()
                .map(|d| format!("#{d}"))
                .collect::<Vec<_>>()
                .join(", ");
            line.push_str(&format!(" (waits on: {deps})"));
        }
        if let Some(n) = &t.note {
            line.push_str(&format!(" — {}", preview(n, 120)));
        }
        out.push_str(&line);
    }
    out
}

/// Load a persisted team dir for read-only inspection
/// (`oah agents`). No model calls, no mutation.
pub fn load_team_files(dir: &Path) -> Result<TeamFiles> {
    let team_path = dir.join("team.json");
    let text = std::fs::read_to_string(&team_path)
        .with_context(|| format!("reading {}", team_path.display()))?;
    let v: Value = serde_json::from_str(&text)
        .with_context(|| format!("parsing {}", team_path.display()))?;
    let session_id = v
        .get("session_id")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let agents: Vec<AgentSnapshot> = match v.get("agents") {
        Some(a) => serde_json::from_value(a.clone()).unwrap_or_default(),
        None => Vec::new(),
    };
    let mut board = Vec::new();
    let board_path = dir.join("board.json");
    if board_path.exists() {
        if let Ok(text) = std::fs::read_to_string(&board_path) {
            if let Ok(bv) = serde_json::from_str::<Value>(&text) {
                if let Some(tasks) = bv.get("tasks") {
                    board = serde_json::from_value(tasks.clone()).unwrap_or_default();
                }
            }
        }
    }
    let mut blackboard = Vec::new();
    let bb_path = dir.join("blackboard.json");
    if bb_path.exists() {
        if let Ok(text) = std::fs::read_to_string(&bb_path) {
            if let Ok(map) = serde_json::from_str::<HashMap<String, BlackboardEntry>>(&text) {
                blackboard = map.into_iter().collect();
                blackboard.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
    }
    Ok(TeamFiles {
        session_id,
        agents,
        board,
        blackboard,
    })
}

/// Remove finished agents' worktrees for the team persisted in
/// `dir` (the `oah agents --clean` operation). Rules:
/// - an agent that is still running keeps its worktree;
/// - a worktree with uncommitted changes is REFUSED and its
///   changes are reported, never silently discarded;
/// - a clean worktree is removed; its branch is deleted only
///   when it carries no commits beyond its base — a branch with
///   commits is kept (and reported) for the user to merge.
/// Returns one report line per agent considered (plus change
/// lines for refusals). The roster file is rewritten with the
/// removed worktrees cleared.
pub fn clean_worktrees(dir: &Path) -> Result<Vec<String>> {
    let mut files = load_team_files(dir)?;
    let mut report: Vec<String> = Vec::new();
    let mut changed = false;
    for a in &mut files.agents {
        let Some(wt) = a.worktree_path.clone() else {
            continue;
        };
        if a.state == AgentState::Running || a.state == AgentState::Starting {
            report.push(format!(
                "{}: skipped — agent is still {}",
                a.name,
                a.state.as_str()
            ));
            continue;
        }
        let wt_path = PathBuf::from(&wt);
        let Some(repo) = crate::worktree::main_root(&wt_path) else {
            report.push(format!(
                "{}: skipped — {wt} is not a git worktree",
                a.name
            ));
            continue;
        };
        let base = a.base_commit.clone().unwrap_or_default();
        let st = crate::worktree::status(&wt_path, &base);
        if st.dirty() {
            report.push(format!(
                "{}: REFUSED — worktree {wt} has uncommitted changes (commit or discard them first):",
                a.name
            ));
            for c in st.changes.iter().take(20) {
                report.push(format!("    {c}"));
            }
            continue;
        }
        match crate::worktree::remove(&repo, &wt_path) {
            Ok(()) => {
                changed = true;
                let branch = a.branch.clone().unwrap_or_default();
                let ahead = if branch.is_empty() || base.is_empty() {
                    0
                } else {
                    crate::worktree::commits_ahead(&repo, &branch, &base)
                };
                if !branch.is_empty() && ahead == 0 {
                    match crate::worktree::delete_branch(&repo, &branch) {
                        Ok(()) => report.push(format!(
                            "{}: worktree removed; branch {branch} deleted (no commits beyond its base)",
                            a.name
                        )),
                        Err(e) => report.push(format!(
                            "{}: worktree removed; branch {branch} kept (delete failed: {e})",
                            a.name
                        )),
                    }
                } else if !branch.is_empty() {
                    report.push(format!(
                        "{}: worktree removed; branch {branch} kept ({ahead} commit(s) beyond its base — merge it with git when ready)",
                        a.name
                    ));
                } else {
                    report.push(format!("{}: worktree removed", a.name));
                }
                a.worktree_path = None;
                a.worktree_note = "worktree removed by cleanup".to_string();
            }
            Err(e) => report.push(format!("{}: removal failed: {e}", a.name)),
        }
    }
    if report.is_empty() {
        report.push("no agent worktrees to clean".to_string());
    }
    if changed {
        let v = json!({
            "session_id": files.session_id,
            "created_at": now_ts(),
            "agents": files.agents,
        });
        if let Ok(text) = serde_json::to_string_pretty(&v) {
            std::fs::write(dir.join("team.json"), text)?;
        }
    }
    Ok(report)
}

// ---------------- chat command parsing ----------------

/// A team-related chat REPL command. Parsing lives here (not in
/// `main.rs`) so it is unit-testable; the REPL only executes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatCommand {
    /// `/agents` (roster) or `/agents <name>` (that agent's
    /// provisioning record).
    Agents(Option<String>),
    Board,
    Focus(String),
    Ask { name: String, question: String },
    TeamStop(String),
    /// Not a team command — the REPL handles the line normally.
    NotTeam,
}

pub fn parse_chat_command(line: &str) -> ChatCommand {
    let line = line.trim();
    if line == "/agents" {
        return ChatCommand::Agents(None);
    }
    if let Some(rest) = line.strip_prefix("/agents ") {
        let name = rest.trim();
        if !name.is_empty() {
            return ChatCommand::Agents(Some(name.to_string()));
        }
    }
    if line == "/board" {
        return ChatCommand::Board;
    }
    if let Some(rest) = line.strip_prefix("/focus ") {
        let name = rest.trim();
        if !name.is_empty() {
            return ChatCommand::Focus(name.to_string());
        }
    }
    if let Some(rest) = line.strip_prefix("/ask ") {
        let rest = rest.trim();
        if let Some((name, question)) = rest.split_once(char::is_whitespace) {
            let question = question.trim();
            if !name.is_empty() && !question.is_empty() {
                return ChatCommand::Ask {
                    name: name.to_string(),
                    question: question.to_string(),
                };
            }
        }
    }
    if let Some(rest) = line.strip_prefix("/teamstop ") {
        let name = rest.trim();
        if !name.is_empty() {
            return ChatCommand::TeamStop(name.to_string());
        }
    }
    ChatCommand::NotTeam
}

#[cfg(test)]
mod tests {
    use super::*;

    fn team_in(dir: &Path, max_agents: usize) -> Arc<Team> {
        Team::create(
            "test-session",
            dir.to_path_buf(),
            TeamSettings {
                enabled: true,
                max_agents,
                default_agent_budget_tokens: None,
                worktrees: true,
            },
            0,
            None,
            dir.to_path_buf(),
        )
        .unwrap()
    }

    /// A team whose working directory is `cwd` (the team dir is
    /// separate) — for worktree tests, where `cwd` is a git repo.
    fn team_with_cwd(team_dir: &Path, cwd: &Path) -> Arc<Team> {
        Team::create(
            "test-session",
            team_dir.to_path_buf(),
            TeamSettings {
                enabled: true,
                max_agents: 4,
                default_agent_budget_tokens: None,
                worktrees: true,
            },
            0,
            None,
            cwd.to_path_buf(),
        )
        .unwrap()
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("oah-team-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn register_enforces_cap_and_duplicates() {
        let dir = temp_dir("cap");
        let team = team_in(&dir, 2);
        team.register("alice", "research", "fake", "fake-1", None, "task a")
            .unwrap();
        team.register("bob", "build", "fake", "fake-1", None, "task b")
            .unwrap();
        let dup = team.register("alice", "x", "fake", "fake-1", None, "again");
        assert!(dup.is_err() && dup.unwrap_err().to_string().contains("already has"));
        let full = team.register("carol", "x", "fake", "fake-1", None, "task c");
        let err = full.unwrap_err().to_string();
        assert!(err.contains("team is full") && err.contains("max_agents = 2"), "{err}");
        // Reserved + unsafe names are refused.
        assert!(team.register("lead", "x", "fake", "fake-1", None, "t").is_err());
        assert!(team.register("a/b", "x", "fake", "fake-1", None, "t").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    fn sample_provisioning() -> Provisioning {
        Provisioning {
            access: AccessProvision {
                tools_allowed: vec!["bash".into(), "read".into(), "team".into()],
                human_only: vec!["git push".into(), "rm -rf".into()],
                workspace: "/tmp/worktrees/alice".into(),
                isolated: true,
                worktree_path: Some("/tmp/worktrees/alice".into()),
                branch: Some("oah-team/alice".into()),
                token_budget: Some(50_000),
                max_steps: 20,
            },
            knowledge: KnowledgeProvision {
                memories: vec![MemoryRef {
                    id: "mem-1".into(),
                    title: "parser rewrite failed on empty input".into(),
                }],
                blackboard_keys: vec!["finding".into()],
                skills: vec!["release-check".into()],
            },
            tools: ToolsProvision {
                names: vec!["bash".into(), "read".into(), "team".into()],
                builtin_count: 2,
                mcp_count: 0,
                harness_count: 1,
                skill_tool: false,
            },
        }
    }

    #[test]
    fn provisioning_is_stored_persisted_and_rendered() {
        let dir = temp_dir("prov");
        let team = team_in(&dir, 4);
        team.register("alice", "research", "fake", "fake-1", None, "task a")
            .unwrap();
        // Nothing stored yet: the record is absent, not empty.
        assert!(team.provisioning("alice").is_none());
        assert!(team.snapshot("alice").unwrap().provisioning.is_none());

        team.set_provisioning("alice", sample_provisioning());
        let stored = team.provisioning("alice").expect("stored at spawn");
        assert_eq!(stored.access.branch.as_deref(), Some("oah-team/alice"));
        assert_eq!(stored.knowledge.memories.len(), 1);
        // Persisted on the roster: a fresh load carries the record.
        let files = load_team_files(&dir).unwrap();
        let alice = files
            .agents
            .iter()
            .find(|a| a.name == "alice")
            .expect("alice persisted");
        let prov = alice.provisioning.as_ref().expect("provisioning persisted");
        assert_eq!(prov.tools.names.len(), 3);
        assert_eq!(prov.access.token_budget, Some(50_000));

        // The full rendering shows all three pillars in full.
        let full = prov.render_full();
        for needle in [
            "ACCESS",
            "KNOWLEDGE",
            "TOOLS",
            "git push",
            "mem-1",
            "parser rewrite failed on empty input",
            "release-check",
            "oah-team/alice",
        ] {
            assert!(full.contains(needle), "render_full missing {needle}:\n{full}");
        }
        // The compact rendering is bounded and marked when cut.
        let compact = prov.render_compact(120);
        assert!(compact.chars().count() <= 121, "{}", compact.chars().count());
        assert!(compact.contains('…'), "truncation must be marked: {compact}");
        let roomy = prov.render_compact(10_000);
        assert!(roomy.contains("[provisioning"));
        assert!(roomy.contains("branch oah-team/alice"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn provisioning_empty_recall_is_an_explicit_empty_list() {
        // The KNOWLEDGE section is never omitted: an agent whose
        // recall found nothing records an empty memories list, and
        // both renderings say so in words.
        let mut prov = sample_provisioning();
        prov.knowledge.memories = Vec::new();
        let text = serde_json::to_string(&prov).unwrap();
        let back: Provisioning = serde_json::from_str(&text).unwrap();
        assert!(back.knowledge.memories.is_empty());
        assert!(text.contains("\"memories\":[]"), "{text}");
        assert!(prov.render_full().contains("recall returned nothing"));
        assert!(prov.render_compact(10_000).contains("none recalled for this task"));
    }

    #[test]
    fn blackboard_last_writer_wins_with_provenance() {
        let dir = temp_dir("bb");
        let team = team_in(&dir, 4);
        team.bb_write("alice", "finding", "first version").unwrap();
        team.bb_write("bob", "finding", "second version\nwith detail").unwrap();
        let e = team.bb_read("finding").unwrap();
        assert_eq!(e.value, "second version\nwith detail");
        assert_eq!(e.writer, "bob");
        // Persisted: a fresh load sees the same state.
        let files = load_team_files(&dir).unwrap();
        assert_eq!(files.blackboard.len(), 1);
        assert_eq!(files.blackboard[0].0, "finding");
        // Digest is bounded: keys + first lines only.
        let digest = team.bb_digest(10);
        assert!(digest.contains("finding"));
        assert!(digest.contains("second version"));
        assert!(!digest.contains("with detail"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn board_claim_conflict_is_refused() {
        let dir = temp_dir("board");
        let team = team_in(&dir, 4);
        let id = team.board_add("alice", "Write the summary", None).unwrap();
        team.board_claim(id, "alice").unwrap();
        // Re-claim by the owner is a no-op; by anyone else, refused.
        team.board_claim(id, "alice").unwrap();
        let err = team.board_claim(id, "bob").unwrap_err().to_string();
        assert!(err.contains("already claimed by 'alice'"), "{err}");
        team.board_complete(id, "alice", "done, 3 sources").unwrap();
        assert!(team.board_claim(id, "bob").is_err());
        let tasks = team.board_list();
        assert_eq!(tasks[0].status, BoardStatus::Done);
        assert_eq!(tasks[0].note.as_deref(), Some("done, 3 sources"));
        // Persisted board loads back.
        let files = load_team_files(&dir).unwrap();
        assert_eq!(files.board.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn board_frontier_dependencies_gate_claims() {
        let dir = temp_dir("boarddeps");
        let team = team_in(&dir, 4);
        let first = team.board_add("alice", "Lay the foundation", None).unwrap();
        let second = team
            .board_add_with_deps("alice", "Frame the walls", &[first])
            .unwrap();
        // Unknown dependency ids are refused at add time.
        assert!(team.board_add_with_deps("alice", "Ghost dep", &[999]).is_err());
        // The dependent cannot be claimed while its blocker is open.
        let err = team.board_claim(second, "bob").unwrap_err().to_string();
        assert!(err.contains("blocked by unfinished"), "{err}");
        // Finish the blocker; the frontier opens.
        team.board_claim(first, "alice").unwrap();
        team.board_complete(first, "alice", "poured").unwrap();
        team.board_claim(second, "bob").unwrap();
        let tasks = team.board_list();
        assert_eq!(tasks[1].blocked_by_list, vec![first]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mailbox_persists_and_queues_for_idle_agent() {
        let dir = temp_dir("mail");
        let team = team_in(&dir, 4);
        team.register("alice", "research", "fake", "fake-1", None, "task")
            .unwrap();
        let msg = TeamMessage::new("lead", "alice", MessageKind::Note, "hello alice");
        let d = team.deliver(msg).unwrap();
        assert_eq!(d, Delivery::Queued);
        // The mailbox file is the durable record.
        let text = std::fs::read_to_string(team.mailbox_path("alice")).unwrap();
        assert!(text.contains("hello alice"));
        assert!(text.contains("\"note\""));
        // The queued message is consumed by the next begin_run.
        let setup = team.begin_run("alice").unwrap();
        assert_eq!(setup.queued.len(), 1);
        assert_eq!(setup.queued[0].text, "hello alice");
        assert_eq!(setup.first_task.as_deref(), Some("task"));
        // A second begin_run while running is refused.
        assert!(team.begin_run("alice").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unknown_recipient_is_an_error() {
        let dir = temp_dir("unknown");
        let team = team_in(&dir, 4);
        let msg = TeamMessage::new("lead", "ghost", MessageKind::Note, "boo");
        assert!(team.deliver(msg).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn remaining_budget_tracks_cumulative_cap() {
        let dir = temp_dir("budget");
        let team = team_in(&dir, 4);
        team.register("alice", "r", "fake", "fake-1", Some(100), "task")
            .unwrap();
        assert_eq!(team.remaining_budget("alice"), Some(100));
        // Simulate a finished run that spent 130 of the 100 cap.
        let mut usage = Usage::default();
        usage.input_tokens = 130;
        let trace = crate::trace::TraceBuilder::new("t", "fake-1").finish("completed", json!("x"), false);
        team.finish_run(
            "alice",
            &crate::agent::AgentStop::TokenBudget,
            1,
            &usage,
            Some(0.0),
            "partial",
            Vec::new(),
            Vec::new(),
            trace,
        );
        assert_eq!(team.remaining_budget("alice"), Some(0));
        let snap = team.snapshot("alice").unwrap();
        assert_eq!(snap.state, AgentState::Done);
        // The finish auto-posted the result to the blackboard.
        let e = team.bb_read("result:alice").unwrap();
        assert_eq!(e.value, "partial");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn chat_command_parsing() {
        assert_eq!(parse_chat_command("/agents"), ChatCommand::Agents(None));
        assert_eq!(
            parse_chat_command("/agents alice"),
            ChatCommand::Agents(Some("alice".into()))
        );
        assert_eq!(parse_chat_command("/board"), ChatCommand::Board);
        assert_eq!(
            parse_chat_command("/focus alice"),
            ChatCommand::Focus("alice".into())
        );
        assert_eq!(
            parse_chat_command("/ask alice what did you find?"),
            ChatCommand::Ask {
                name: "alice".into(),
                question: "what did you find?".into()
            }
        );
        assert_eq!(
            parse_chat_command("/teamstop bob"),
            ChatCommand::TeamStop("bob".into())
        );
        assert_eq!(parse_chat_command("hello there"), ChatCommand::NotTeam);
        assert_eq!(parse_chat_command("/model fake:x"), ChatCommand::NotTeam);
        assert_eq!(parse_chat_command("/ask alice"), ChatCommand::NotTeam);
        assert_eq!(parse_chat_command("/focus"), ChatCommand::NotTeam);
    }

    #[test]
    fn deliver_during_finishing_queues_instead_of_going_live() {
        // Regression: an ask delivered in the window between a
        // run's last inbox drain and finish_run used to enter the
        // finished run's channel, where nobody would drain it —
        // the asker hung until timeout. While finishing,
        // deliveries must queue (and be visible to has_queued_ask
        // so the asker can resume the agent).
        let dir = temp_dir("finishing");
        let team = team_in(&dir, 4);
        team.register("alice", "r", "fake", "fake-1", None, "task").unwrap();
        let _setup = team.begin_run("alice").unwrap();
        team.begin_finish("alice");
        let mut msg = TeamMessage::new("lead", "alice", MessageKind::Ask, "are you there?");
        msg.correlation_id = Some("corr-1".to_string());
        let d = team.deliver(msg).unwrap();
        assert_eq!(d, Delivery::Queued);
        assert!(team.has_queued_ask("alice", "corr-1"));
        assert!(!team.has_queued_ask("alice", "corr-other"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stop_idle_agent_marks_stopped() {
        // Regression: request_stop's idle path persisted the
        // roster while still holding the agents lock, and
        // persist_roster -> snapshots() re-locks it — a
        // self-deadlock that hung `oah chat` on exit after /ask.
        let dir = temp_dir("stopidle");
        let team = team_in(&dir, 4);
        team.register("alice", "r", "fake", "fake-1", None, "task").unwrap();
        let msg = team.request_stop("user", "alice").unwrap();
        assert!(msg.contains("marked stopped"), "{msg}");
        assert_eq!(team.snapshot("alice").unwrap().state, AgentState::Stopped);
        // Stopping again is a no-op report, not an error.
        let msg = team.request_stop("user", "alice").unwrap();
        assert!(msg.contains("already stopped"), "{msg}");
        // stop_all over a stopped + an idle agent also returns.
        team.register("bob", "r", "fake", "fake-1", None, "task").unwrap();
        team.stop_all("user");
        assert_eq!(team.snapshot("bob").unwrap().state, AgentState::Stopped);
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---------------- worktrees ----------------

    fn git_in(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn make_repo(tag: &str) -> PathBuf {
        let dir = temp_dir(tag);
        git_in(&dir, &["init", "-q"]);
        std::fs::write(dir.join("shared.txt"), "base\n").unwrap();
        git_in(&dir, &["add", "."]);
        git_in(
            &dir,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "base",
            ],
        );
        dir
    }

    fn finish_quick(team: &Team, name: &str, text: &str) {
        let trace = crate::trace::TraceBuilder::new("t", "fake-1")
            .finish("completed", json!("x"), false);
        team.finish_run(
            name,
            &crate::agent::AgentStop::Completed,
            1,
            &Usage::default(),
            Some(0.0),
            text,
            Vec::new(),
            Vec::new(),
            trace,
        );
    }

    #[test]
    fn worktree_prepare_in_repo_isolates_and_records() {
        if !crate::worktree::git_available() {
            return;
        }
        let repo = make_repo("wt-repo");
        let tdir = temp_dir("wt-team");
        let team = team_with_cwd(&tdir, &repo);
        team.register("alice", "r", "fake", "fake-1", None, "task")
            .unwrap();
        let path = team.prepare_worktree("alice").expect("worktree created");
        assert!(path.join("shared.txt").exists());
        assert_eq!(
            std::fs::read_to_string(path.join("shared.txt")).unwrap(),
            "base\n"
        );
        let snap = team.snapshot("alice").unwrap();
        assert_eq!(snap.branch.as_deref(), Some("oah-team/alice"));
        assert!(snap.worktree_path.is_some());
        assert!(snap.base_commit.is_some());
        assert!(snap.worktree_note.is_empty());
        let span = team.collect_span().expect("events recorded");
        assert!(
            span.children.iter().any(|s| s.name == "team_worktree"),
            "worktree event must be in the trace"
        );
        std::fs::remove_dir_all(&repo).ok();
        std::fs::remove_dir_all(&tdir).ok();
    }

    #[test]
    fn worktree_prepare_outside_repo_warns_and_shares() {
        if !crate::worktree::git_available() {
            return;
        }
        let dir = temp_dir("wt-norepo");
        let team = team_in(&dir, 4);
        team.register("bob", "r", "fake", "fake-1", None, "task")
            .unwrap();
        assert!(team.prepare_worktree("bob").is_none());
        let snap = team.snapshot("bob").unwrap();
        assert!(snap.branch.is_none());
        assert!(
            snap.worktree_note.contains("not inside a git repository"),
            "the fallback must be visible in the agent's status: {}",
            snap.worktree_note
        );
        let span = team.collect_span().expect("events recorded");
        assert!(
            span.children.iter().any(|s| s.name == "team_worktree"),
            "the fallback warning must be in the trace"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn worktree_finish_summary_and_clean_rules() {
        if !crate::worktree::git_available() {
            return;
        }
        let repo = make_repo("wt-clean");
        let tdir = temp_dir("wt-team-clean");
        let team = team_with_cwd(&tdir, &repo);
        for name in ["alice", "bob"] {
            team.register(name, "r", "fake", "fake-1", None, "task")
                .unwrap();
            team.prepare_worktree(name).unwrap();
        }
        // Alice leaves an uncommitted change; bob finishes clean.
        let alice_wt = team.worktree_path("alice").unwrap();
        std::fs::write(alice_wt.join("shared.txt"), "alice\n").unwrap();
        finish_quick(&team, "alice", "alice report");
        finish_quick(&team, "bob", "bob report");
        // The finish recorded the worktree summary on her status
        // and in her blackboard result.
        let snap = team.snapshot("alice").unwrap();
        let ws = snap.work_summary.clone().unwrap();
        assert!(ws.contains("oah-team/alice"), "{ws}");
        assert!(ws.contains("uncommitted"), "{ws}");
        let e = team.bb_read("result:alice").unwrap();
        assert!(e.value.contains("worktree:"), "{}", e.value);
        // Clean #1: alice REFUSED (dirty), bob removed and his
        // empty branch deleted.
        let report = clean_worktrees(&tdir).unwrap().join("\n");
        assert!(report.contains("alice: REFUSED"), "{report}");
        assert!(report.contains("shared.txt"), "{report}");
        assert!(alice_wt.exists(), "a dirty worktree is never removed");
        assert!(
            report.contains("bob: worktree removed; branch oah-team/bob deleted"),
            "{report}"
        );
        // Commit alice's change: clean #2 removes the worktree
        // and KEEPS her branch with its commit.
        git_in(&alice_wt, &["add", "."]);
        git_in(
            &alice_wt,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "alice change",
            ],
        );
        let report = clean_worktrees(&tdir).unwrap().join("\n");
        assert!(
            report.contains("alice: worktree removed; branch oah-team/alice kept (1 commit(s)"),
            "{report}"
        );
        assert!(!alice_wt.exists());
        // The branch really survived with her content; bob's is gone.
        let shown = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["show", "oah-team/alice:shared.txt"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&shown.stdout), "alice\n");
        let bob_branch = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "--verify", "refs/heads/oah-team/bob"])
            .output()
            .unwrap();
        assert!(!bob_branch.status.success());
        std::fs::remove_dir_all(&repo).ok();
        std::fs::remove_dir_all(&tdir).ok();
    }

    #[test]
    fn collect_span_drains_events_and_traces() {
        let dir = temp_dir("collect");
        let team = team_in(&dir, 4);
        assert!(team.collect_span().is_none());
        team.register("alice", "r", "fake", "fake-1", None, "task").unwrap();
        let span = team.collect_span().expect("spawn recorded a span");
        assert_eq!(span.name, "team");
        assert!(span.children.iter().any(|s| s.name == "team_spawn"));
        // Drained: a second collect is empty.
        assert!(team.collect_span().is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
