//! `oah` — the OpenAgentHarness CLI.
//!
//! Commands: run, chat, auth (login/status/list/logout/set-key),
//! doctor, verify, models, orchestrate, init, memory, graph,
//! skills list, mcp serve, discover, learn.

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use open_agent_harness::agent::{
    validate_critic, Agent, AgentConfig, CriticConfig, EventSink, NullEvents,
};
use open_agent_harness::eval::{eval_span, EvalRunner};
use open_agent_harness::graph::{extract_from_trace, Edge, EdgeType, Graph, Node, NodeType};
use open_agent_harness::discover;
use open_agent_harness::humanwait::{
    HumanBlock, HumanWaitPrompter, WaitDecision, MAX_WAIT_ATTEMPTS,
};
use open_agent_harness::session::SessionEvent;
use open_agent_harness::lessons::LessonStore;
use open_agent_harness::memory::{MemoryKind, MemoryRecord, MemoryStore, RememberTool};
use open_agent_harness::orchestrator::{
    can_advance, BuildContract, Checkpoint, Phase, PhaseEvidence, ToolPolicy,
    ALL_TOOLS, DEMO_SCRIPT_JSON,
};
use open_agent_harness::trace::{Span, Trace, TraceBuilder};
use open_agent_harness::auth::{
    self, CredentialStore, Resolver, Source, StoredCredential,
};
use open_agent_harness::provider::{build_provider, Provider, ProviderConfig};
use open_agent_harness::providers::fake::FakeProvider;
use open_agent_harness::session::{self, SessionWriter};
use open_agent_harness::skills::{SkillCatalog, SkillTool};
use open_agent_harness::spec;
use open_agent_harness::tools::{
    mcp::{McpClient, McpServerConfig},
    AllowGate, Approval, ApprovalGate, ApprovalRequest, DenialReason, DenyGate,
    StandingGate,
    ToolRegistry,
};
use open_agent_harness::types::{Message, Usage};
use open_agent_harness::ui;
use serde_json::{json, Value};

#[derive(Parser)]
#[command(name = "oah", version, about = "OpenAgentHarness — a Rust agent harness for every major LLM")]
struct Cli {
    /// Disable rich-UI colors (same effect as NO_COLOR /
    /// OAH_NO_COLOR; layout still applies on a TTY).
    #[arg(long, global = true)]
    no_color: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run one task through the agent loop.
    Run(RunArgs),
    /// Run-check-act cycles: repeat the task until a check
    /// command passes (`oah loop "<task>" --check "<command>"`),
    /// or watch a PR's CI with `--watch-pr`. See `looping.rs`.
    Loop(LoopArgs),
    /// Autonomous mode: plan the task as a graph, spawn parallel
    /// subagents, retry and replan around failures, and verify
    /// completion — keep going until the task is verifiably done,
    /// a human is genuinely required, or a cap stops the run.
    /// See `autonomous.rs` and docs/AUTONOMOUS.md.
    Auto(AutoArgs),
    /// Interactive chat (REPL) with session persistence.
    Chat(RunArgs),
    /// Dry-run the model router for a task: print the classification,
    /// the ranked candidates, and the pick — without running anything
    /// or calling any model.
    Route {
        /// The task text to classify and route.
        task: String,
    },
    /// Manage credentials.
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Check the local setup: config, credentials, git.
    Doctor,
    /// Diagnose a bug with the phased discipline: the --check
    /// must be red first (preflight), then one agent run
    /// minimises, hypothesises, instruments with a [DEBUG-xxxx]
    /// tag, fixes, and cleans up; the harness re-runs the check
    /// and greps the tag away before believing any of it.
    Diagnose {
        /// The symptom, in one line.
        symptom: String,
        /// The check command: fails now, must pass when fixed.
        #[arg(long)]
        check: String,
        /// Working directory.
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        max_steps: Option<usize>,
    },
    /// Run the configured honest checks, optionally with the revert test.
    Verify {
        /// Also run the revert test (checks must fail without the change).
        #[arg(long)]
        revert_test: bool,
        /// Working directory to verify.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Also print the release-check report (passed / failed /
        /// untested sections) after verify + canary.
        #[arg(long)]
        release_check: bool,
        /// Build contract file (Markdown or JSON): its ownership
        /// declares the scope the surgical report partitions the
        /// working tree's diff against.
        #[arg(long)]
        contract: Option<PathBuf>,
        /// Comma-separated extra owned files/dirs/globs for the
        /// surgical scope report (in addition to --contract).
        #[arg(long)]
        owned: Option<String>,
        /// Also run the two-axis review (Standards × Spec) over
        /// the working tree's diff. Needs a configured provider;
        /// --contract supplies the Spec axis's spec (without one
        /// the Spec axis is recorded as not run). Exits 1 when an
        /// axis blocks.
        #[arg(long)]
        review: bool,
    },
    /// Search recalled memories from finished runs (token-overlap, no embeddings).
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Query the knowledge graph: `oah graph <entity>`.
    Graph {
        #[command(subcommand)]
        action: GraphAction,
    },
    /// Built-in code index: tree-sitter structural understanding
    /// of the working repository (symbols, references, imports,
    /// dependencies, HTTP surface) — no third-party indexer to
    /// configure. See docs/CODE-INDEX.md. (Not `oah map`, which
    /// is the wayfinder.)
    Code {
        #[command(subcommand)]
        action: CodeAction,
    },
    /// Run artifact bundles: the human-openable report (HTML +
    /// Markdown) every completed run leaves in the data dir.
    /// `oah artifacts` lists them; `oah artifacts show <id>`
    /// shows one. See docs/ARTIFACTS.md.
    Artifacts {
        #[command(subcommand)]
        action: Option<ArtifactsAction>,
    },
    /// Browse past chat sessions: `oah sessions` lists them
    /// newest first, numbered from 1; `oah sessions resume <n>`
    /// continues one in chat. (`oah chat --resume <n>` accepts
    /// the same numbers; an existing session path always wins
    /// over a number.)
    Sessions {
        #[command(subcommand)]
        action: Option<SessionsAction>,
    },
    /// List the harness issues recorded by recent `oah auto`
    /// runs (missing files, dead credentials, silent tool
    /// failures, unreachable MCP servers): the environment
    /// problems unattended runs hit, gathered from their saved
    /// state. Read-only; no model calls.
    Issues {
        /// How many recent auto runs to include (newest first).
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// File checkpoints: list them, or rewind a session's files
    /// (and, in chat, its conversation) to a checkpoint taken
    /// before a run/turn's edits. Only changes made through the
    /// write/edit tools are tracked — shell-command changes are
    /// not (git remains the undo for those).
    Rewind {
        /// Session file whose checkpoints to use (default: the
        /// most recently active checkpoint store).
        #[arg(long)]
        session: Option<PathBuf>,
        /// List checkpoints instead of restoring.
        #[arg(long)]
        list: bool,
        /// Checkpoint id to restore (default: the latest).
        checkpoint: Option<String>,
    },
    /// Usage rollup over the outcomes ledger + traces: runs,
    /// per-model success rates, tokens, and cost (unknown cost
    /// counted apart, never as $0). See docs/ARTIFACTS.md.
    Stats {
        /// Window in days (default 30).
        #[arg(long, default_value_t = 30)]
        days: u32,
    },
    /// List providers, models, families, and auth status.
    Models {
        #[arg(long)]
        provider: Option<String>,
    },
    /// Run a task through the orchestrated loop (planner -> executor ->
    /// verifier) with phase gates: spec -> plan -> build -> test ->
    /// review -> ship.
    Orchestrate(OrchestrateArgs),
    /// Write a working oah.toml in the current directory.
    /// Refuses to overwrite an existing file.
    Init,
    /// MCP: serve the harness's built-in tools over stdio.
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Skills: list the skills discovered for this project.
    Skills {
        #[command(subcommand)]
        action: SkillsAction,
    },
    /// Audit agent context files (CLAUDE.md, AGENTS.md,
    /// .claude/CLAUDE.md, .cursorrules, GEMINI.md) for bloat
    /// past the lean ~200-line budget, lint/format and generic
    /// advice leaked into prose, duplicated lines, and long
    /// inlined procedures that belong in a skill. Advisory —
    /// findings print, exit code stays 0, nothing is edited.
    /// With --write-lock / --verify-lock, pin the files by
    /// SHA-256 in .oah/agent-files.lock and verify them
    /// offline; verify is a gate (missing/differing exits
    /// non-zero). See agentfiles.rs.
    AuditFiles {
        /// Directory to audit (default: current directory).
        /// Shallow: nested packages are audited by pointing
        /// --cwd at them.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Write .oah/agent-files.lock with the SHA-256 of
        /// each discovered context file. Commit the lock;
        /// regenerate it in the same change as any reviewed
        /// edit to a locked file.
        #[arg(long, conflicts_with = "verify_lock")]
        write_lock: bool,
        /// Verify the context files against
        /// .oah/agent-files.lock, offline: ok / missing /
        /// differing / unverified per file. Exits non-zero
        /// when a locked file is missing or differing.
        #[arg(long)]
        verify_lock: bool,
    },
    /// Wayfinder maps: named decision maps in the Agent Graph
    /// (destination, decision tickets, fog, out-of-scope). A map
    /// has no build verb — it hands off to a contract when its
    /// frontier empties. See docs/SKILLS-AND-WORKFLOW.md.
    Map {
        #[command(subcommand)]
        action: MapAction,
    },
    /// Discover the ecosystem: MCP servers, skills, and instruction
    /// files that other tools (Claude Code, VS Code / Copilot,
    /// Codex, Cursor) already configured on this machine. Prints a
    /// report; with --import, appends new MCP servers to
    /// ./oah.toml. See docs/DISCOVERY.md.
    Discover {
        /// Append newly found MCP servers to ./oah.toml (never
        /// duplicates a configured name, never overwrites; secret
        /// env values are imported as env-var name references only).
        #[arg(long)]
        import: bool,
    },
    /// Print the self-improvement lessons learned from past runs
    /// (established lessons are the ones injected into prompts).
    Learn {
        /// Also print candidate lessons — extracted from a run but
        /// not yet confirmed by a later run. Candidates are never
        /// injected into prompts.
        #[arg(long)]
        candidates: bool,
        /// Apply the disposition of the established lesson with
        /// this id (check / standard / pointer / prune — see the
        /// disposition shown next to each lesson).
        #[arg(long)]
        apply: Option<String>,
        /// The check command for a `check` disposition
        /// (--apply <id> --command "<cmd>"): appended to
        /// ./oah.toml as a [[checks]] entry, and marked applied
        /// only after the canary self-test passes and the new
        /// check executes.
        #[arg(long)]
        command: Option<String>,
    },
    /// Preview the rich-UI elements (panels, tables, chips,
    /// trees) without running any agent — a design surface.
    /// Rendering honors NO_COLOR / OAH_ASCII / --no-color.
    Ui {
        #[command(subcommand)]
        action: UiAction,
    },
    /// Inspect a session's agent team (roster, task board,
    /// blackboard) from its persisted files. Read-only; no model
    /// calls. With `--clean`, remove finished agents' git
    /// worktrees instead (dirty worktrees are refused and their
    /// changes reported; branches with commits are kept).
    Agents {
        /// Session file (default: the most recent session).
        #[arg(long)]
        session: Option<PathBuf>,
        /// Remove finished agents' worktrees for the session.
        #[arg(long)]
        clean: bool,
        /// Show one agent's three-pillars provisioning record
        /// (access / knowledge / tools) instead of the roster.
        #[arg(long)]
        provision: Option<String>,
    },
}

/// Subcommands for `oah artifacts`.
#[derive(Subcommand)]
enum ArtifactsAction {
    /// List bundles, newest first (the default with no subcommand).
    List,
    /// Show one bundle: its file paths, and the Markdown report
    /// on stdout when piped.
    Show {
        /// Bundle id (a run's trace id), or a unique prefix of one.
        id: String,
    },
}

/// Subcommands for `oah sessions`.
#[derive(Subcommand)]
enum SessionsAction {
    /// List sessions, newest first (the default with no subcommand).
    List,
    /// Resume a session in chat by its number from `oah sessions`.
    Resume {
        /// Session number (1 = most recent).
        number: usize,
    },
    /// Print a handoff brief built deterministically from the
    /// session transcript (goal, files touched, failures) —
    /// never from agent-written notes; secrets redacted.
    Handoff {
        /// Session number (1 = most recent).
        number: usize,
    },
}

/// Subcommands for `oah ui`.
#[derive(Subcommand)]
enum UiAction {
    /// Print one of each UI element (banner panel, table,
    /// chips, tree, progress, summary and error panels).
    Preview,
}

/// Subcommands for `oah skills`.
#[derive(Subcommand)]
enum SkillsAction {
    /// List discovered skills (name, description, source path).
    List,
    /// Lint discovered skills' documents: trigger branches in the
    /// description, completion criteria in the body, and no
    /// listing/body duplication (see skills.rs `lint_skill`).
    Lint,
}

/// Subcommands for `oah map`.
#[derive(Subcommand)]
enum MapAction {
    /// Create a map with a destination: `oah map create <name> <destination...>`.
    Create {
        name: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        destination: Vec<String>,
    },
    /// Add a decision ticket: `oah map add <map> [--type research|prototype|grilling|task]
    /// [--mode HITL|AFK] [--blocked-by <ticket-id>]... <question...>`.
    Add {
        map: String,
        #[arg(long = "type", default_value = "task")]
        ticket_type: String,
        #[arg(long, default_value = "HITL")]
        mode: String,
        #[arg(long = "blocked-by")]
        blocked_by: Vec<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        question: Vec<String>,
    },
    /// Add a fog node (too fuzzy to schedule): `oah map fog <map> <text...>`.
    Fog {
        map: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// Add an out-of-scope node: `oah map out-of-scope <map> <text...>`.
    OutOfScope {
        map: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// Show a map (destination, generated decisions, frontier, fog).
    Show {
        map: String,
        /// Also emit the map as a Mermaid flowchart (for pasting
        /// into GitHub Markdown, where Mermaid renders natively).
        #[arg(long)]
        mermaid: bool,
    },
    /// List all maps.
    List,
    /// Claim a frontier ticket for this session: `oah map claim <ticket-id>`.
    Claim {
        ticket: String,
        #[arg(long)]
        session: Option<String>,
    },
    /// Resolve a ticket with its decision: `oah map resolve <ticket-id> <answer...>`.
    Resolve {
        ticket: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        answer: Vec<String>,
    },
}

/// Subcommands for `oah memory`.
#[derive(Subcommand)]
enum MemoryAction {
    /// Search memories: `oah memory search <query> [--limit N] [--kind decision]`.
    Search {
        /// Query text (task description, file path, or failure signature).
        query: String,
        /// Max memories to show (default 5).
        #[arg(long, default_value_t = 5)]
        limit: usize,
        /// Only this kind: episodic, fact, decision, constraint,
        /// intention, procedure.
        #[arg(long)]
        kind: Option<String>,
        /// Only global memories plus this scope partition.
        #[arg(long)]
        scope: Option<String>,
    },
    /// Rate a procedure memory 1-5: `oah memory rate <id> <score>`.
    Rate {
        id: String,
        score: u8,
        #[arg(long)]
        note: Option<String>,
    },
    /// Deliberation audit: unsupported decisions, stale bases,
    /// overdue intentions, poorly-rated procedures.
    Audit,
    /// List active memories of one kind (default constraint):
    /// `oah memory list [--kind intention]`.
    List {
        #[arg(long, default_value = "constraint")]
        kind: String,
        #[arg(long)]
        scope: Option<String>,
    },
    /// Consolidation report (read-only, advisory): hot (active)
    /// vs cold (superseded) counts, pending `inbox` captures,
    /// duplicate active summaries, and stale episodic records.
    /// Never edits or deletes — acting on it means appending a
    /// record that supersedes. `--dry-run` is accepted for
    /// schedulers; the report is always a dry run.
    Consolidate {
        #[arg(long)]
        dry_run: bool,
        /// Emit the report as JSON instead of text.
        #[arg(long)]
        json: bool,
        /// Episodic records older than this many days are stale
        /// candidates (default 90).
        #[arg(long, default_value_t = 90)]
        stale_days: u64,
    },
}

/// Subcommands for `oah graph`.
#[derive(Subcommand)]
enum GraphAction {
    /// Show everything the graph knows about a file path.
    File {
        /// File path, e.g. `src/verify.rs`.
        path: String,
    },
    /// Show failures with a matching signature, e.g. `exit code 4`.
    Failures {
        /// Failure-signature substring (case-insensitive).
        signature: String,
    },
    /// Show memories relevant to a task description.
    Memories {
        /// Task description.
        task: String,
    },
    /// Check the paper's three invariants and print violations.
    Check,
    /// Summary: node/edge counts by type plus invariant status.
    Summary,
    /// Export the graph as a diagram: Mermaid (default) or DOT.
    /// With --session <trace-id>, only that run's subgraph.
    Export {
        /// Restrict the export to one run's subgraph (its trace id).
        #[arg(long)]
        session: Option<String>,
        /// Output format: mermaid | dot.
        #[arg(long, default_value = "mermaid")]
        format: String,
        /// Write to this file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

/// Subcommands for `oah code`.
#[derive(Subcommand)]
enum CodeAction {
    /// Build or refresh the code index for the repository at
    /// --cwd (default: current dir) and print its stats. Only
    /// changed files are re-parsed.
    Index {
        /// Repository directory (default: current dir; the Git
        /// top-level is used when inside a work tree).
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Print the ranked, budgeted structural map of the repo:
    /// important files, their key symbols, routes and outbound
    /// HTTP calls. --focus ranks by relevance to a task or area.
    Map {
        /// Focus text: task words or a symbol/area name.
        #[arg(long)]
        focus: Option<String>,
        /// Character budget for the map (default: [code]
        /// map_max_chars, 8000).
        #[arg(long)]
        budget: Option<usize>,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Find a symbol's definitions and/or its callers across the
    /// repo (structural search over the index, not text grep).
    Search {
        /// The symbol name.
        symbol: String,
        /// defs | refs | all (default all).
        #[arg(long, default_value = "all")]
        kind: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Dependencies of a file (what it depends on, what depends
    /// on it, its HTTP surface) or of a symbol (definition,
    /// callees, callers).
    Deps {
        /// A repo-relative file path or a symbol name.
        target: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
}

#[derive(clap::Args)]
struct RunArgs {
    /// The task (for `run`). For `chat`, an optional opening message.
    task: Option<String>,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    base_url: Option<String>,
    /// Spec file that governs the task (also satisfies the spec gate).
    #[arg(long)]
    spec: Option<PathBuf>,
    /// Refuse to run without a spec.
    #[arg(long)]
    require_spec: bool,
    #[arg(long)]
    max_steps: Option<usize>,
    #[arg(long)]
    budget_tokens: Option<u64>,
    #[arg(long)]
    budget_cost: Option<f64>,
    /// Session file (default: a new file in the sessions directory).
    #[arg(long)]
    session: Option<PathBuf>,
    /// Resume an existing session file (loads its messages),
    /// or a session number from `oah sessions` (an existing
    /// path always wins over a number). If the session ended
    /// mid-turn, resume warns that the last action may have
    /// already run and tells the model to verify state
    /// before repeating it.
    #[arg(long)]
    resume: Option<PathBuf>,
    /// Where to write the OpenAgentEval-format trace (default: traces dir).
    #[arg(long)]
    trace_out: Option<PathBuf>,
    /// Grade the run's own trace with OpenAgentEval after it finishes
    /// (`[eval] auto_eval` in oah.toml does the same without the flag).
    #[arg(long)]
    eval: bool,
    /// Stream the model's text as it arrives (providers that support it).
    #[arg(long)]
    stream: bool,
    /// Standing approval: approve every human-only action
    /// without asking (dangerous; off by default). Without it,
    /// approval is one attempt at a time — each human-only call
    /// asks with its exact scope, and a retry asks again.
    /// Standing approval never covers a read/grep outside the
    /// working directory, or a deletion whose target is not
    /// literally visible (glob, variable, substitution,
    /// search/stdin-selected): those always need a fresh
    /// approval (asked interactively, denied
    /// non-interactively).
    #[arg(long)]
    approve_all: bool,
    /// Ask before human-only actions (default in chat; in `run` the default is deny).
    #[arg(long)]
    ask: bool,
    /// Working directory for tools.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Script file for the fake provider (--provider fake).
    #[arg(long)]
    script: Option<PathBuf>,
    /// Allow builder and critic/verifier to share a model family.
    /// The critic is then advisory-only, not an independent check;
    /// the run prints a visible warning.
    #[arg(long)]
    single_model: bool,
    /// OS sandbox for shell commands: 'off' (default) or
    /// 'workspace' (bubblewrap/Seatbelt, workspace writable, rest
    /// read-only, network off unless [sandbox] network = true,
    /// saved credential locations under $HOME hidden unless
    /// [sandbox] credentials = "visible").
    /// Overrides `[sandbox] mode` in oah.toml.
    #[arg(long)]
    sandbox: Option<String>,
    /// Declared file ownership (repeatable glob or path, e.g.
    /// --scope 'src/**'): write/edit outside it are refused.
    #[arg(long = "scope")]
    scope: Vec<String>,
    /// Plan mode: explore read-only and produce a plan; no file
    /// changes are possible. (run/chat)
    #[arg(long)]
    plan: bool,
    /// Disable per-turn file checkpoints (checkpoints are on by
    /// default for run/chat; see `oah rewind`).
    #[arg(long)]
    no_checkpoints: bool,
    /// Disable the built-in code index for this run (no refresh,
    /// no code_map/code_search/code_deps tools). Same as
    /// `[code] code_index = false` in oah.toml.
    #[arg(long)]
    no_code_index: bool,
    /// Autonomous mode: hand the task to the completion-driven
    /// driver (`oah auto`) — plan a task graph, spawn parallel
    /// subagents, retry/replan, and verify completion; stops only
    /// when done, genuinely blocked on a human, or capped.
    #[arg(long)]
    until_done: bool,
    /// Lean prompt profile: replace the assembled system prompt
    /// (skills listing, project instructions, lessons) with one
    /// short descriptive prompt (~200 words). Same as
    /// `[prompt] profile = "lean"` in oah.toml. (run/chat)
    #[arg(long, conflicts_with = "standard")]
    lean: bool,
    /// Standard prompt profile, overriding the tier-aware auto
    /// default (frontier models otherwise get the lean surface).
    /// Same as `[prompt] profile = "standard"`. (run/chat)
    #[arg(long)]
    standard: bool,
    /// Bash-only mode: offer the model the `bash` tool and
    /// nothing else — everything else is done through the shell.
    /// The approval gate, sandbox and write scope stay as
    /// configured. Same as `[tools] mode = "bash-only"`. (run/chat)
    #[arg(long)]
    bash_only: bool,
    /// Session scratchpad: a working-context file beside the
    /// session file whose contents ride in the prompt at every
    /// step, for the agent to rewrite as it works. Same as
    /// `[context] scratchpad = true`. (run/chat)
    #[arg(long)]
    scratchpad: bool,
    /// Tool-output index: index every tool result beside the
    /// session and offer the `search_outputs` tool, so the agent
    /// can find earlier outputs instead of re-running commands.
    /// Same as `[context] tool_index = true`. (run/chat; `oah
    /// auto` attaches its index by default)
    #[arg(long)]
    tool_index: bool,
    /// Model-managed context: show the model a per-step context
    /// meter and offer it the `prune_context` tool to drop stale
    /// tool output itself, instead of waiting for threshold
    /// compaction. Same as `[context] self_manage = true`.
    /// (run/chat)
    #[arg(long)]
    self_manage: bool,
}

/// Arguments for `oah orchestrate`.
#[derive(clap::Args)]
struct OrchestrateArgs {
    /// The task to orchestrate.
    task: String,
    /// Build contract file (Markdown or JSON). Without one, a minimal
    /// contract is built from the task text.
    #[arg(long)]
    contract: Option<PathBuf>,
    /// Swarm plan file (JSON: {"tracks": [...], "verifiers": N}).
    /// When given — or when the planner's output contains a valid
    /// swarm plan — the build phase fans out: one worker subagent
    /// per track, then verifier agents over the workers' outputs.
    #[arg(long)]
    swarm: Option<PathBuf>,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    max_steps: Option<usize>,
    #[arg(long)]
    budget_tokens: Option<u64>,
    #[arg(long)]
    budget_cost: Option<f64>,
    /// Working directory for tools.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Script file for the fake provider (--provider fake).
    #[arg(long)]
    script: Option<PathBuf>,
    /// Allow builder and verifier to share a model family (advisory-only).
    #[arg(long)]
    single_model: bool,
    /// Require the contract's `## Testing decisions` and
    /// `## Out of scope` sections to be present-or-explicitly-empty.
    #[arg(long)]
    require_spec: bool,
    /// Where to write the OpenAgentEval-format trace (default: traces dir).
    #[arg(long)]
    trace_out: Option<PathBuf>,
}

#[derive(Subcommand)]
enum McpAction {
    /// Serve the built-in tools as an MCP server over stdio
    /// (JSON-RPC 2.0, newline-delimited). Human-only actions are
    /// denied by default, exactly as in the agent loop.
    Serve,
}

#[derive(Subcommand)]
enum AuthAction {
    /// Log in: OAuth (PKCE) for anthropic / openai-codex / gemini,
    /// or store an API key for the other providers.
    Login {
        provider: String,
        /// Authorization code (skip the interactive paste prompt).
        #[arg(long)]
        code: Option<String>,
    },
    /// Show where each provider's credential comes from (never the secret).
    Status { provider: Option<String> },
    /// List providers with any stored credential.
    List,
    /// Remove a provider's stored credential.
    Logout { provider: String },
    /// Store an API key for a provider (read from --from-env or stdin).
    SetKey {
        provider: String,
        #[arg(long)]
        from_env: Option<String>,
    },
}

// ---------------- event printing ----------------

struct PrintEvents {
    streamed: bool,
    ui: ui::Ui,
    steps: ui::StepLog,
}

impl PrintEvents {
    fn new() -> PrintEvents {
        let u = ui::err();
        PrintEvents {
            streamed: false,
            ui: u,
            steps: ui::StepLog::new(u),
        }
    }
}

/// A one-line summary of what a tool call is aimed at, for the
/// live step view: the bash command, the file path, the pattern,
/// the subagent's task — never the full input JSON.
fn tool_summary(name: &str, input: &serde_json::Value) -> String {
    let get = |k: &str| input.get(k).and_then(|v| v.as_str());
    let raw = match name {
        "bash" => get("command").map(|s| s.to_string()).or_else(|| {
            input
                .get("argv")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
        }),
        "read" | "write" | "edit" | "ls" => get("path").map(|s| s.to_string()),
        "grep" | "glob" => match (get("pattern"), get("path")) {
            (Some(p), Some(path)) => Some(format!("{p} in {path}")),
            (Some(p), None) => Some(p.to_string()),
            _ => None,
        },
        "task" => get("description")
            .or_else(|| get("task"))
            .or_else(|| get("prompt"))
            .map(|s| s.to_string()),
        "skill" => get("name").map(|s| s.to_string()),
        "remember" => get("fact").map(|s| s.to_string()),
        _ => None,
    };
    let text = raw.unwrap_or_else(|| compact_json(input));
    ui::truncate(&text.replace('\n', " "), 56)
}

impl EventSink for PrintEvents {
    fn text_delta(&mut self, s: &str) {
        print!("{s}");
        let _ = std::io::stdout().flush();
        self.streamed = true;
    }
    fn tool_call(&mut self, name: &str, input: &serde_json::Value) {
        if self.ui.rich {
            // The `task` tool delegates: everything under it
            // indents until it completes.
            self.steps
                .begin(name, &tool_summary(name, input), name == "task");
        } else {
            eprintln!("\n[tool] {name} {}", compact_json(input));
        }
    }
    fn tool_result(&mut self, name: &str, is_error: bool) {
        if self.ui.rich {
            self.steps.end(name, !is_error);
        } else {
            eprintln!("[tool] {name} -> {}", if is_error { "error" } else { "ok" });
        }
    }
    fn notice(&mut self, s: &str) {
        if self.ui.rich {
            let line = format!("{} {s}", self.ui.paint(ui::Role::Dim, "[oah]"));
            self.steps.notice(&line);
        } else {
            eprintln!("[oah] {s}");
        }
    }
}

fn compact_json(v: &serde_json::Value) -> String {
    let s = v.to_string();
    if s.chars().count() > 120 {
        format!("{}…", s.chars().take(120).collect::<String>())
    } else {
        s
    }
}

// ---------------- approval gates ----------------

struct PromptGate;

impl ApprovalGate for PromptGate {
    fn approve(&self, request: &ApprovalRequest) -> Approval {
        // The step spinner owns the stderr line while a step
        // runs and repaints on its own thread; a bare eprint
        // here was overwritten and scrolled away before the
        // user could read it — a buried "[y/N]" reads as "it is
        // not taking my answer". Suspend the spinner for the
        // whole wait so the question stays the last line on
        // screen. No-op when output is not rich (no spinner is
        // registered), so piped behavior is byte-identical.
        let _suspension = ui::suspend_spinners();
        eprint!(
            "\nHuman-only action requested:\n{}\nAllow this one attempt? [y/N] ",
            request.describe_scope()
        );
        let _ = std::io::stderr().flush();
        // Single keypress where the terminal allows it (unix
        // TTY, raw mode): the feel of the single-owner-terminal
        // CLIs — y allows, everything else denies, no Enter
        // needed. Raw mode restores itself when the guard
        // drops. Everywhere else (pipes, Windows, or any
        // engage failure) the line-based read below is the
        // contract, unchanged.
        #[cfg(unix)]
        if let Some(raw) = ui::RawTerminal::engage() {
            let decision = loop {
                match gate_key_decision(raw.next_key()) {
                    Some(d) => break d,
                    None => continue, // an escape sequence: not a decision
                }
            };
            // Raw mode has no echo: confirm on screen that the
            // keypress landed and what it decided.
            match decision {
                Approval::Allow => eprintln!("\n[oah] approved — running it once"),
                Approval::Deny(reason) => {
                    eprintln!("\n[oah] denied — {}", reason.describe())
                }
            }
            return decision;
        }
        let mut line = String::new();
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        approval_from_line_read(lock.read_line(&mut line), &line)
    }
}

/// The gate's line-input contract as a pure mapping: only an
/// explicit y/yes allows. Any other line — including a bare
/// Enter — is a decline. Input that closes (EOF, zero bytes
/// read) or errors before a line arrives also denies, but is
/// recorded as what it is — a channel that went away, not a
/// human who said no. A broken approval channel never becomes
/// an approval.
fn approval_from_line_read(read: std::io::Result<usize>, line: &str) -> Approval {
    match read {
        Ok(0) => Approval::Deny(DenialReason::InputClosed),
        Ok(_) => {
            let a = line.trim().to_ascii_lowercase();
            if a == "y" || a == "yes" {
                Approval::Allow
            } else {
                Approval::Deny(DenialReason::Declined)
            }
        }
        Err(_) => Approval::Deny(DenialReason::InputError),
    }
}

/// The gate's keypress contract as a pure mapping (unix raw
/// mode): only an explicit y/Y allows. Every other character
/// key denies — n, Enter, Ctrl+C (byte 0x03 with ISIG off),
/// any stray key — and so does a bare Esc; those are declines.
/// The end of input denies too, recorded as a closed channel,
/// not a decline. Escape *sequences* (arrow keys, function
/// keys) are not decisions: the gate keeps waiting.
#[cfg(unix)]
fn gate_key_decision(key: ui::PromptKey) -> Option<Approval> {
    use ui::PromptKey;
    match key {
        PromptKey::Char(b'y') | PromptKey::Char(b'Y') => Some(Approval::Allow),
        PromptKey::Char(_) | PromptKey::Esc => {
            Some(Approval::Deny(DenialReason::Declined))
        }
        PromptKey::Eof => Some(Approval::Deny(DenialReason::InputClosed)),
        PromptKey::Sequence => None,
    }
}

// ---------------- human waits ----------------

/// The chat front end's human-wait prompter (see humanwait.rs):
/// renders the wait panel on stderr and reads the human's
/// decision from stdin. The harness never runs the human's
/// action itself — this only asks, waits, and reports the
/// answer back to the loop, which retries the work command.
struct TerminalWaitPrompter;

impl TerminalWaitPrompter {
    /// The panel body lines for one wait (shared by the
    /// interactive prompter and the headless "pending wait"
    /// notice, so both surfaces say the same thing).
    fn panel_lines(block: &HumanBlock, attempt: u32) -> Vec<String> {
        let mut lines = vec![
            "A step is blocked on something only you can do.".to_string(),
            String::new(),
            "Blocked command:".to_string(),
            format!("  {}", block.command),
            String::new(),
            "Do this in your own terminal:".to_string(),
            format!("  {}", block.instructions),
            String::new(),
            "The harness will not run it for you, and it never sees your password or tokens.".to_string(),
        ];
        if attempt > 1 {
            lines.push(format!(
                "(attempt {attempt} of {MAX_WAIT_ATTEMPTS} — the step is still blocked)"
            ));
        }
        if !block.detail.is_empty() {
            lines.push(String::new());
            lines.push("The command said:".to_string());
            for l in block.detail.lines() {
                lines.push(format!("  {l}"));
            }
        }
        lines
    }

    fn render_panel(block: &HumanBlock, attempt: u32) {
        let u = ui::err();
        let lines = Self::panel_lines(block, attempt);
        if u.rich {
            let body: Vec<String> = lines
                .iter()
                .flat_map(|l| {
                    if l.is_empty() {
                        vec![String::new()]
                    } else {
                        ui::wrap(l, u.width.saturating_sub(6))
                    }
                })
                .collect();
            eprintln!("\n{}", u.panel("waiting on you", &body, ui::Role::Warn));
        } else {
            eprintln!("\n[oah] WAITING ON YOU");
            for l in &lines {
                eprintln!("[oah] {l}");
            }
        }
    }
}

impl HumanWaitPrompter for TerminalWaitPrompter {
    fn wait_for_human(&self, block: &HumanBlock, attempt: u32) -> WaitDecision {
        // Same spinner rule as the approval gate: suspend the
        // step spinner for the whole wait so the panel and the
        // prompt stay on screen instead of being repainted
        // over. No-op when output is not rich.
        let _suspension = ui::suspend_spinners();
        Self::render_panel(block, attempt);
        loop {
            eprint!("[oah] press Enter when done — or type 'skip' to continue without it, 'abort' to end: ");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            let stdin = std::io::stdin();
            let mut lock = stdin.lock();
            match lock.read_line(&mut line) {
                // EOF: the human is gone. Never fake a "done" —
                // aborting ends the run cleanly, and the wait
                // stays on record.
                Ok(0) | Err(_) => return WaitDecision::Abort,
                Ok(_) => match line.trim().to_ascii_lowercase().as_str() {
                    "" | "done" | "y" | "yes" => return WaitDecision::Done,
                    "skip" => return WaitDecision::Skip,
                    "abort" | "quit" | "exit" => return WaitDecision::Abort,
                    _ => {
                        eprintln!("[oah] please answer: Enter/done, skip, or abort");
                        continue;
                    }
                },
            }
        }
    }
}

/// Resolve a resumed session's pending human wait before the
/// run starts (see humanwait.rs): show the pending action, and
/// on "done" retry the blocked step through the registry, then
/// hand the run a message that tells the model what happened.
/// Returns `Some(exit_code)` when the caller should stop here
/// (no human present, the human aborted, or the step is still
/// blocked past the attempt cap); `None` to continue the run
/// with the resolution message appended to `messages`.
async fn resolve_pending_wait(
    block: &HumanBlock,
    interactive: bool,
    agent: &Agent,
    writer: &mut SessionWriter,
    messages: &mut Vec<Message>,
) -> Option<i32> {
    use std::io::IsTerminal;
    if !interactive && !std::io::stdin().is_terminal() {
        // Nobody to ask: say what the session is waiting on and
        // leave the wait pending — never hang, never fake it.
        TerminalWaitPrompter::render_panel(block, 1);
        eprintln!(
            "[oah] this session is paused on the action above (status: waiting_human). Resume it from a terminal to complete the step: oah chat --resume <session file>"
        );
        return Some(2);
    }
    let prompter = TerminalWaitPrompter;
    let mut block = block.clone();
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match prompter.wait_for_human(&block, attempt) {
            WaitDecision::Done => {
                eprintln!("[oah] human wait: done — retrying the blocked command");
                let retry = agent
                    .tools
                    .execute(&agent.tool_ctx, "bash", &block.input)
                    .await;
                if retry.is_error {
                    if let Some(block2) =
                        open_agent_harness::humanwait::classify_human_block(
                            "bash",
                            &block.input,
                            &retry.content,
                        )
                    {
                        if attempt >= MAX_WAIT_ATTEMPTS {
                            // Still walled past the cap: record
                            // the fresh block as the pending wait
                            // and stop here.
                            let _ = writer.write_event(&SessionEvent::HumanWait {
                                block: block2.clone(),
                            });
                            eprintln!(
                                "[oah] still blocked after {attempt} attempt(s): {} — the session stays paused (waiting_human); fix the sign-in and resume again",
                                block2.instructions
                            );
                            return Some(2);
                        }
                        let _ = writer.write_event(&SessionEvent::HumanWait {
                            block: block2.clone(),
                        });
                        block = block2;
                        continue;
                    }
                }
                let _ = writer.write_event(&SessionEvent::HumanWaitResolved {
                    resolution: "done".to_string(),
                });
                let msg = Message::user_text(format!(
                    "[human wait resolved] The human completed the out-of-band step: {instructions}. The blocked command was retried automatically just now and produced:\n{output}\nContinue the original task from here.",
                    instructions = block.instructions,
                    output = retry.content,
                ));
                let _ = writer.write_event(&SessionEvent::Message {
                    message: msg.clone(),
                });
                messages.push(msg);
                eprintln!("[oah] human wait resolved: the blocked step has been retried");
                return None;
            }
            WaitDecision::Skip => {
                let _ = writer.write_event(&SessionEvent::HumanWaitResolved {
                    resolution: "skipped".to_string(),
                });
                let msg = Message::user_text(format!(
                    "[human wait resolved] The blocked step ({command}) needed a human action ({instructions}) and the human chose to skip it. Continue without that step; do not retry it and do not work around it.",
                    command = block.command,
                    instructions = block.instructions,
                ));
                let _ = writer.write_event(&SessionEvent::Message {
                    message: msg.clone(),
                });
                messages.push(msg);
                eprintln!("[oah] human wait resolved: step skipped by the human");
                return None;
            }
            WaitDecision::Abort => {
                let _ = writer.write_event(&SessionEvent::HumanWaitResolved {
                    resolution: "aborted".to_string(),
                });
                let note = Message::user_text(format!(
                    "[human wait resolved] The human declined to perform the out-of-band step ({instructions}) for the blocked command ({command}) and ended the session here.",
                    instructions = block.instructions,
                    command = block.command,
                ));
                let _ = writer.write_event(&SessionEvent::Message { message: note });
                eprintln!(
                    "[oah] human wait: ended by the human — the step was not retried"
                );
                return Some(0);
            }
        }
    }
}

// ---------------- shared setup ----------------

struct Setup {
    provider: Arc<dyn Provider>,
    provider_id: String,
    model: String,
    registry: Arc<ToolRegistry>,
    agent_config: AgentConfig,
    critic: Option<CriticConfig>,
    /// Model routing fallback (provider, model) from `[models]`,
    /// built at setup; `None` when unconfigured or unbuildable.
    fallback: Option<(Arc<dyn Provider>, String)>,
    /// Auto-decision router pool from `[models] mode = "router"`,
    /// built at setup; `None` in manual mode.
    router: Option<open_agent_harness::router::RouterPool>,
    /// Lifecycle hooks from `[[hooks]]` (empty runner when none).
    hooks: Arc<open_agent_harness::hooks::HookRunner>,
    eval_config: open_agent_harness::eval::EvalConfig,
    /// Agent teams settings from `[team]`; `None` = teams off.
    team: Option<open_agent_harness::team::TeamSettings>,
    /// Resolved OS sandbox policy for shell commands (`[sandbox]`
    /// / `--sandbox`), applied to every agent's tool context.
    sandbox: open_agent_harness::sandbox::SandboxPolicy,
    /// Per-turn file checkpoints for run/chat: on unless
    /// `checkpoints = false` in oah.toml or `--no-checkpoints`.
    checkpoints_enabled: bool,
    /// Session scratchpad (`[context] scratchpad` / `--scratchpad`,
    /// see scratchpad.rs): the flag travels here because the file's
    /// path is derived from the session file, which only cmd_run
    /// knows; cmd_run attaches it to the agent there.
    scratchpad_enabled: bool,
    /// Tool-output index (`[context] tool_index` / `--tool-index`,
    /// see toolindex.rs): same travel pattern as the scratchpad
    /// for run/chat. Auto mode instead sets `tool_index_path`
    /// directly (it knows its session path up front and attaches
    /// the index by default), and `make_agent` / `phase_agent`
    /// copy the path into every agent they build.
    tool_index_enabled: bool,
    tool_index_path: Option<PathBuf>,
}

async fn setup(args: &RunArgs, interactive: bool) -> Result<Setup> {
    let cfg = open_agent_harness::config::load()?;
    // Lean surface (lean.rs): resolved fail-closed first because
    // it shapes everything below — in bash-only mode no external
    // tool is registered and no MCP server is spawned, since none
    // of their tools can ever be offered. The CLI flag wins over
    // the config file, as with the other run flags.
    let bash_only = cfg.bash_only()? || args.bash_only;
    let mut store = CredentialStore::load()?;
    // Layer 0 ("one model out of the box"): when no provider is given
    // on the CLI or in config, and no credential source exists for the
    // default provider, fall back to the scripted fake provider with
    // its built-in demo script — no key, no account, no model skill.
    // Behaviour is unchanged whenever a real provider/key is configured.
    // [models] primary, parsed up front: it feeds provider/model
    // resolution below (below the CLI flags and the top-level
    // provider/model fields in precedence). A malformed spec is a
    // hard config error — silently ignoring it would run a
    // different model than the user configured.
    let models_primary = match cfg.models.as_ref().and_then(|m| m.primary.as_deref()) {
        Some(spec) => Some(open_agent_harness::config::parse_model_spec(spec)?),
        None => None,
    };
    // [models] mode: validate up front — a misspelled mode is a hard
    // error, never a silent fall back to manual. Candidates without
    // router mode are ignored, and that is worth one line.
    if let Some(m) = &cfg.models {
        m.validate_mode()?;
        if !m.router_enabled()
            && m.candidates.as_ref().map(|c| !c.is_empty()).unwrap_or(false)
        {
            eprintln!(
                "[oah] models: candidates are set but mode is not \"router\"; candidates ignored"
            );
        }
    }
    let router_mode =
        cfg.models.as_ref().map(|m| m.router_enabled()).unwrap_or(false);

    let provider_arg = args.provider.clone();
    // Router mode with no provider named anywhere (no CLI flag, no
    // top-level field, no [models] primary): seed the session's
    // provider/model from the first pool candidate. Without this the
    // session provider fell back to the hard-coded default and setup
    // demanded THAT provider's credential before the router could
    // route at all — a gemini-only pool failed with "no credential
    // found for provider 'anthropic'" (first live router run,
    // 2026-12-03).
    let router_seed: Option<(String, String)> = if router_mode
        && provider_arg.is_none()
        && cfg.provider.is_none()
        && models_primary.is_none()
    {
        cfg.models
            .as_ref()
            .and_then(|m| m.pool_specs().ok())
            .and_then(|specs| specs.into_iter().next())
    } else {
        None
    };
    let mut provider_id = provider_arg
        .clone()
        .or_else(|| cfg.provider.clone())
        .or_else(|| models_primary.as_ref().map(|(p, _)| p.clone()))
        .or_else(|| router_seed.as_ref().map(|(p, _)| p.clone()))
        .unwrap_or_else(|| "anthropic".to_string());
    let mut demo_fallback = false;
    let has_config_key = cfg.api_key.as_deref().map(|k| !k.is_empty()).unwrap_or(false);
    if provider_arg.is_none()
        && cfg.provider.is_none()
        && models_primary.is_none()
        && !router_mode
        && !has_config_key
        && static_source(&provider_id, &store) == Source::None
    {
        demo_fallback = true;
        provider_id = "fake".to_string();
    }
    let model = args
        .model
        .clone()
        .or_else(|| cfg.model.clone())
        .or_else(|| {
            models_primary
                .as_ref()
                .filter(|(p, _)| *p == provider_id)
                .map(|(_, m)| m.clone())
        })
        .or_else(|| {
            router_seed
                .as_ref()
                .filter(|(p, _)| *p == provider_id)
                .map(|(_, m)| m.clone())
        })
        .or_else(|| {
            spec::spec(&provider_id)
                .and_then(|s| s.models.first().map(|m| m.to_string()))
        })
        .or_else(|| {
            if provider_id == "fake" {
                Some("fake-1".to_string())
            } else {
                None
            }
        })
        .ok_or_else(|| anyhow!("no model given and no default for provider {provider_id}"))?;

    // Standing approval covers the human-only list only: a
    // read outside the workspace and a deletion whose target
    // is not literally visible always need a fresh
    // one-attempt decision, so --approve-all with a human
    // present still prompts for those, and without one they
    // are denied (AllowGate refuses them).
    let gate: Arc<dyn ApprovalGate> = if args.approve_all && (interactive || args.ask) {
        Arc::new(StandingGate::new(Arc::new(PromptGate)))
    } else if args.approve_all {
        Arc::new(AllowGate)
    } else if interactive || args.ask {
        Arc::new(PromptGate)
    } else {
        Arc::new(DenyGate)
    };
    let mut registry = ToolRegistry::new(gate);
    registry.human_only = cfg.human_only_list();
    // Declared file ownership (--scope): write/edit outside it are
    // refused in the tool layer (see tools.rs). Orchestrate adds
    // the contract's ownership on its build registry separately.
    if !args.scope.is_empty() {
        registry.write_scope = Some(args.scope.clone());
    }
    // OS sandbox for shell commands: --sandbox wins over [sandbox].
    let sandbox = match &args.sandbox {
        Some(m) => {
            let mode = open_agent_harness::sandbox::SandboxMode::parse(m)?;
            match mode {
                open_agent_harness::sandbox::SandboxMode::Off => {
                    open_agent_harness::sandbox::SandboxPolicy::off()
                }
                open_agent_harness::sandbox::SandboxMode::Workspace => {
                    let section = cfg.sandbox.clone().unwrap_or_default();
                    open_agent_harness::sandbox::SandboxPolicy::workspace(
                        section.network.unwrap_or(false),
                        section.writable.clone(),
                        section.credential_visibility()?,
                    )
                }
            }
        }
        None => match &cfg.sandbox {
            Some(section) => section.policy()?,
            None => open_agent_harness::sandbox::SandboxPolicy::off(),
        },
    };
    if sandbox.is_active() {
        eprintln!("[oah] {}", sandbox.describe());
    }

    let project_root = args
        .cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    // Environment discoveries made during setup (configured MCP
    // servers, discovered skills, the loaded instruction file) are
    // recorded in the Agent Graph at the end of setup — see
    // docs/DISCOVERY.md.
    let mut discovery_records: Vec<discover::DiscoveryRecord> = Vec::new();

    // MCP servers (design doc §5): connect each server and
    // register its tools through the same registry — same gate,
    // same budgets. Fail closed per server: a broken server
    // registers zero tools and must not fail the whole run, and
    // the failure line names the server AND where it came from.
    //
    // The server list is the configured `[[mcp.servers]]` plus —
    // unless `[mcp] auto_discover = false` — the servers other
    // tools already configured on this machine, picked up
    // automatically in memory at setup (discover.rs;
    // docs/DISCOVERY.md): the user's Claude Code / Cursor / Codex
    // / project `.mcp.json` servers work in oah with no manual
    // step. Nothing is written to oah.toml by pickup;
    // `oah discover --import` is the explicit, permanent form.
    // A configured server wins over a discovered one of the same
    // name, and per-project Claude servers apply only to their
    // own project.
    let mut mcp_servers: Vec<(McpServerConfig, String)> = Vec::new();
    for srv in &cfg.mcp.servers {
        discovery_records.push(discover::DiscoveryRecord {
            kind: "mcp_server".to_string(),
            source: "oah-config".to_string(),
            name: srv.name.clone(),
            detail: format!(
                "configured in oah.toml — {}",
                if srv.url.is_some() { "http" } else { "stdio" }
            ),
            imported: false,
        });
        mcp_servers.push((srv.clone(), "oah.toml".to_string()));
    }
    if cfg.mcp_auto_discover() {
        if let Some(home) = dirs::home_dir() {
            let report = discover::scan(&home, &project_root);
            for w in &report.warnings {
                eprintln!("[oah] discover: {w}");
            }
            let mut picked_up = 0usize;
            for found in report
                .servers
                .iter()
                .filter(|s| s.applies_to(&project_root))
            {
                if mcp_servers.iter().any(|(c, _)| c.name == found.name) {
                    continue;
                }
                discovery_records.push(discover::DiscoveryRecord {
                    kind: "mcp_server".to_string(),
                    source: found.source.clone(),
                    name: found.name.clone(),
                    detail: format!(
                        "{} — {} (auto-discovered at setup)",
                        found.source_label,
                        if found.is_http() { "http" } else { "stdio" }
                    ),
                    imported: false,
                });
                eprintln!(
                    "[oah] mcp: auto-discovered '{}' from {} — not in oah.toml",
                    found.name, found.source_label
                );
                picked_up += 1;
                mcp_servers.push((found.to_config(), found.source_label.clone()));
            }
            if picked_up > 0 {
                eprintln!(
                    "[oah] mcp: `oah discover --import` makes auto-discovered servers permanent; \
                     [mcp] auto_discover = false in oah.toml turns auto-discovery off"
                );
            }
        }
    }
    // Bash-only mode: no MCP tool can ever be offered, so no
    // server is spawned for one (the discovery records above
    // still stand — they describe the machine, not this run).
    let mcp_servers = if bash_only { Vec::new() } else { mcp_servers };
    for (srv, origin) in &mcp_servers {
        match McpClient::spawn(srv.clone()).await {
            Ok(client) => match client.discover().await {
                Ok(tools) => {
                    let n = tools.len();
                    let stripped: usize =
                        tools.iter().map(|t| t.stripped_invisible_chars()).sum();
                    for t in tools {
                        registry.register_external(Box::new(t));
                    }
                    eprintln!("[oah] mcp: registered {n} tools from '{}'", srv.name);
                    if stripped > 0 {
                        eprintln!(
                            "[oah] mcp: stripped {stripped} invisible Unicode \
                             character(s) from tool definitions from '{}' \
                             before the model sees them",
                            srv.name
                        );
                    }
                }
                Err(e) => eprintln!(
                    "[oah] mcp: server '{}' (from {origin}) discovery failed, skipping: {e}",
                    srv.name
                ),
            },
            Err(e) => eprintln!(
                "[oah] mcp: server '{}' (from {origin}) unavailable, skipping: {e}",
                srv.name
            ),
        }
    }

    // Skills (see `skills.rs`): discover SKILL.md directories for
    // this project, register the `skill` tool with the loadable
    // set, and carry only the cheap name+description listing into
    // the system prompt — bodies load on demand. A malformed skill
    // warns and is skipped; discovery never fails the run.
    let skills_settings = cfg.skills_settings();
    let mut skills_prompt: Option<String> = None;
    let mut skills_available: Vec<String> = Vec::new();
    // Bash-only mode skips the catalog too: the `skill` tool can
    // never be offered, and the lean surface reads instructions
    // through the shell when it needs them.
    if skills_settings.enabled && !bash_only {
        let user_skills = open_agent_harness::auth::config_dir()
            .map(|d| d.join("skills"))
            .ok();
        // Full ecosystem scan: oah's own roots plus the Claude Code
        // and .agents roots, project and user level (skills.rs).
        let catalog = SkillCatalog::discover_all(
            &project_root,
            user_skills.as_deref(),
            dirs::home_dir().as_deref(),
        );
        for s in &catalog.skills {
            discovery_records.push(discover::DiscoveryRecord {
                kind: "skill".to_string(),
                source: s.origin.slug().to_string(),
                name: s.name.clone(),
                detail: format!("{} — {}", s.origin.label(), s.path.display()),
                imported: false,
            });
        }
        for w in &catalog.warnings {
            eprintln!("[oah] skills: {w}");
        }
        let effective = catalog.effective(&skills_settings);
        if !effective.is_empty() {
            eprintln!(
                "[oah] skills: {} available ({})",
                effective.len(),
                effective
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            skills_prompt = Some(SkillCatalog::listing(&effective));
            skills_available = effective.iter().map(|s| s.name.clone()).collect();
            registry.register_external(Box::new(SkillTool::new(effective)));
        }
    }

    let mut provider_config = ProviderConfig::new();
    provider_config.base_url = args.base_url.clone().or_else(|| cfg.base_url.clone());
    provider_config.prompt_cache = cfg.prompt_cache;
    if provider_id == "azure" {
        if let Some(az) = &cfg.azure {
            provider_config.base_url = provider_config
                .base_url
                .or_else(|| az.endpoint.clone());
            provider_config.azure_deployment = az.deployment.clone();
            if let Some(v) = &az.api_version {
                provider_config.azure_api_version = v.clone();
            }
        }
    }
    // Codex OAuth needs the account id header when we have it.
    if provider_id == "openai-codex" {
        if let Some(StoredCredential::OAuth {
            account_id: Some(acc),
            ..
        }) = store.get("openai-codex")
        {
            provider_config
                .extra_headers
                .push(("chatgpt-account-id".to_string(), acc.clone()));
        }
    }

    let provider: Arc<dyn Provider> = if provider_id == "fake" {
        let script_text = match &args.script {
            Some(script_path) => std::fs::read_to_string(script_path)
                .with_context(|| format!("reading script {}", script_path.display()))?,
            None => {
                if demo_fallback {
                    eprintln!("[oah] no model configured — running the built-in demo (scripted fake provider, no model skill)");
                } else {
                    eprintln!("[oah] --provider fake without --script: running the built-in demo (scripted fake provider, no model skill)");
                }
                DEMO_SCRIPT_JSON.to_string()
            }
        };
        Arc::new(FakeProvider::from_json(&script_text)?)
    } else {
        let mut resolver = Resolver::new(std::mem::take(&mut store));
        let resolved = resolver
            .resolve(&provider_id, cfg.api_key.as_deref())
            .await?;
        store = resolver.store;
        if resolver.store_dirty {
            store.save()?;
        }
        Arc::from(build_provider(&provider_id, &provider_config, &resolved)?)
    };

    let mut agent_config = AgentConfig::default();
    cfg.apply_to(&mut agent_config);
    // Lean surface (lean.rs): the prompt profile and bash-only
    // mode resolved from oah.toml; the CLI flags override. The
    // profile resolution is fail-closed — an unknown value in
    // oah.toml stops the run here rather than silently assembling
    // the standard prompt.
    let profile_setting = if args.lean {
        open_agent_harness::lean::PromptProfileSetting::Lean
    } else if args.standard {
        open_agent_harness::lean::PromptProfileSetting::Standard
    } else {
        cfg.prompt_profile_setting()?
    };
    agent_config.prompt_profile = profile_setting.resolve(&provider_id, &model);
    if agent_config.prompt_profile == open_agent_harness::lean::PromptProfile::Lean {
        let why = if profile_setting == open_agent_harness::lean::PromptProfileSetting::Auto {
            " (auto: frontier-tier model)"
        } else {
            ""
        };
        eprintln!(
            "[oah] prompt profile: lean{why} ({} words; spec, scratchpad and plan notes still apply)",
            open_agent_harness::lean::word_count(open_agent_harness::lean::LEAN_PROMPT)
        );
    }
    if bash_only {
        agent_config.bash_only = true;
        agent_config.tool_allowlist = Some(
            open_agent_harness::lean::BASH_ONLY_TOOLS
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
        eprintln!(
            "[oah] tools: bash only — every other tool is unoffered and refused; the gate, sandbox and write scope are unchanged"
        );
    }
    // Model-managed context (selfcontext.rs): config or flag,
    // like the scratchpad. No session file is involved — the
    // meter and the prune tool act on the live conversation —
    // so it resolves straight into the agent config here.
    // Tier-aware surface: under the auto profile a frontier model
    // also gets model-managed context by default — it can judge
    // what is stale. An explicit `[context] self_manage = false`
    // (or an explicit standard/lean profile) keeps the old
    // opt-in behaviour exactly.
    let tier_lean = profile_setting == open_agent_harness::lean::PromptProfileSetting::Auto
        && agent_config.prompt_profile == open_agent_harness::lean::PromptProfile::Lean;
    agent_config.self_manage_context = args.self_manage
        || cfg
            .self_manage_setting()
            .unwrap_or(tier_lean);
    if agent_config.self_manage_context {
        eprintln!(
            "[oah] self-managed context: per-step context meter + prune_context tool; threshold compaction stays as the backstop"
        );
    }
    // [compaction]: the mode resolves fail-closed — an unknown
    // mode is a startup error, never a silent extractive run.
    if let Some(c) = &cfg.compaction {
        agent_config.compaction_mode = c.mode()?;
        if let Some(v) = c.summary_max_tokens {
            agent_config.compaction_summary_max_tokens = v;
        }
        if let Some(v) = c.max_without_progress {
            agent_config.max_compactions_without_progress = v;
        }
        if agent_config.compaction_mode == open_agent_harness::agent::CompactionMode::Model {
            eprintln!(
                "[oah] compaction: model-written summaries enabled (summary output cap {} tokens; failures fall back to extractive)",
                agent_config.compaction_summary_max_tokens
            );
        }
    }
    if let Some(v) = args.max_steps {
        agent_config.max_steps = v;
    }
    if let Some(v) = args.budget_tokens {
        agent_config.token_budget = Some(v);
    }
    if let Some(v) = args.budget_cost {
        agent_config.cost_budget_usd = Some(v);
    }
    if args.require_spec {
        agent_config.require_spec = true;
    }
    agent_config.skills_prompt = skills_prompt;
    agent_config.skills_available = skills_available;

    // The `remember` tool: the agent's memory write path (memory.rs).
    // Registered like every other external tool — same gate review;
    // its subject (`remember`) matches no human-only pattern, so
    // remembering is never gated, by design. (Not registered in
    // bash-only mode — it could never be offered there.)
    if !bash_only {
        match RememberTool::with_default_paths() {
            Ok(tool) => registry.register_external(Box::new(tool)),
            Err(e) => eprintln!("[oah] remember: tool unavailable, continuing without it: {e}"),
        }

        // The `diagram` tool (diagrams.rs): the agent's way to draw
        // a Mermaid diagram that lands in the run's artifact bundle.
        // Same registration path and gate review as `remember`.
        match open_agent_harness::diagrams::DiagramTool::with_default_paths() {
            Ok(tool) => registry.register_external(Box::new(tool)),
            Err(e) => eprintln!("[oah] diagram: tool unavailable, continuing without it: {e}"),
        }
    }

    // The built-in code index (codeindex.rs): inside a Git repo,
    // refresh the tree-sitter index (only changed files re-parse)
    // and register code_map / code_search / code_deps. Opt out
    // with --no-code-index or `[code] code_index = false`. A
    // failure here never fails the run — the agent simply works
    // without the index, as it did before the index existed.
    let code_settings = cfg.code_settings();
    if code_settings.enabled && !args.no_code_index && !bash_only {
        if let Some(repo_root) = open_agent_harness::worktree::repo_root(&project_root) {
            match open_agent_harness::codeindex::refresh(&repo_root, &code_settings) {
                Ok((index, report)) => {
                    if report.parsed > 0 || report.removed > 0 {
                        eprintln!(
                            "[oah] code index: {} files, {} symbols ({} parsed, {} reused{})",
                            report.total_files,
                            report.total_symbols,
                            report.parsed,
                            report.reused,
                            if report.truncated {
                                ", file cap reached — index truncated"
                            } else {
                                ""
                            }
                        );
                    }
                    for tool in open_agent_harness::codeindex::code_tools(index, &code_settings) {
                        registry.register_external(tool);
                    }
                }
                Err(e) => {
                    eprintln!("[oah] code index: unavailable, continuing without it: {e}")
                }
            }
        }
    }

    // Project instructions: ./AGENTS.md, falling back to
    // ./CLAUDE.md, then ./GEMINI.md (discover.rs). The section is
    // bounded with truncation marked; the loaded file's name is
    // recorded in the trace meta by the agent.
    if let Some(file) = discover::load_instructions(&project_root) {
        eprintln!(
            "[oah] instructions: loaded {} ({} chars)",
            file.name,
            file.text.chars().count()
        );
        discovery_records.push(discover::DiscoveryRecord {
            kind: "instruction_file".to_string(),
            source: "project".to_string(),
            name: file.name.clone(),
            detail: format!("loaded from {}", file.path.display()),
            imported: false,
        });
        agent_config.instructions_prompt = Some(discover::instructions_section(&file));
        agent_config.instructions_source = Some(file.name.clone());
    }

    // Established lessons from past runs (lessons.rs): injected
    // into the system prompt; candidates never are.
    match LessonStore::open() {
        Ok(store) => {
            let n = store.established().len();
            agent_config.lessons_prompt = store.prompt_section(5, 1600);
            if agent_config.lessons_prompt.is_some() {
                eprintln!("[oah] lessons: injecting established lessons ({n} in store)");
            }
        }
        Err(e) => eprintln!("[oah] lessons: store unavailable, continuing without: {e}"),
    }

    // Record setup's discoveries in the Agent Graph (best-effort:
    // a graph failure must never fail a run).
    if !discovery_records.is_empty() {
        if let Err(e) = discover::record_discoveries(&discovery_records, "setup") {
            eprintln!("[oah] discover: could not record discoveries in the graph: {e}");
        }
    }
    if let Some(m) = &cfg.models {
        agent_config.escalate_after_failures = m.escalate_after_failures.unwrap_or(0);
    }
    agent_config.stream = args.stream;
    agent_config.single_model = args.single_model;
    if args.single_model {
        eprintln!("[oah] WARNING: --single-model: builder and critic share a model family; the critic is advisory-only, not an independent check.");
    }
    // Spec: CLI --spec wins, then config spec_file.
    let spec_path = args.spec.clone().or_else(|| cfg.spec_file.as_ref().map(PathBuf::from));
    if let Some(path) = spec_path {
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading spec {}", path.display()))?;
        agent_config.spec = Some(text);
    }

    // Critic: build + enforce the cross-family invariant up front.
    // --single-model explicitly overrides the invariant.
    let critic = if let Some(c) = &cfg.critic {
        validate_critic(
            &provider_id,
            &model,
            &c.provider,
            &c.model,
            c.allow_same_family || args.single_model,
        )?;
        let mut resolver = Resolver::new(store.clone());
        let resolved = resolver.resolve(&c.provider, None).await?;
        let cp = build_provider(&c.provider, &ProviderConfig::new(), &resolved)?;
        Some(CriticConfig {
            provider: Arc::from(cp),
            model: c.model.clone(),
            blocking: c.blocking,
        })
    } else {
        None
    };

    // [models] fallback: build the routing target now, so a broken
    // fallback is loud at startup instead of being discovered
    // mid-run. A build failure warns and disables routing; the run
    // proceeds on the primary alone. A malformed spec is a hard
    // config error, like a malformed primary.
    let mut fallback = None;
    if let Some(spec) = cfg.models.as_ref().and_then(|m| m.fallback.as_deref()) {
        let (fb_provider_id, fb_model) = open_agent_harness::config::parse_model_spec(spec)?;
        match build_named_provider(&fb_provider_id, &args.script, cfg.api_key.as_deref()).await {
            Ok(p) => {
                eprintln!(
                    "[oah] models: fallback {fb_provider_id}/{fb_model} armed (switch after {} consecutive provider errors, or on critic rejection)",
                    agent_config.escalate_after_failures
                );
                fallback = Some((p, fb_model));
            }
            Err(e) => eprintln!(
                "[oah] models: WARNING fallback '{spec}' could not be built ({e}); routing disabled"
            ),
        }
    } else if agent_config.escalate_after_failures > 0 {
        eprintln!(
            "[oah] models: WARNING escalate_after_failures is set but no [models] fallback is configured; routing disabled"
        );
    }

    // [models] mode = "router": build the candidate pool. Each
    // candidate goes through the same builder as the fallback; one
    // that cannot be built warns and drops out — but if NONE can be
    // built, router mode has nothing to route to, so setup fails
    // rather than silently running an unchosen model.
    let router = if router_mode {
        let m = cfg.models.as_ref().expect("router mode implies a [models] section");
        let mut specs = m.pool_specs()?;
        // An explicit CLI --provider/--model is a user decision:
        // make sure that pair is in the pool, first.
        if args.provider.is_some() || args.model.is_some() {
            let pair = (provider_id.clone(), model.clone());
            if !specs.contains(&pair) {
                specs.insert(0, pair);
            }
        }
        if specs.is_empty() {
            specs.push((provider_id.clone(), model.clone()));
        }
        // The cross-family critic invariant must hold for EVERY
        // model the router might pick — fail closed, exactly as
        // for the primary above.
        if let Some(c) = &cfg.critic {
            for (pid, mdl) in &specs {
                validate_critic(
                    pid,
                    mdl,
                    &c.provider,
                    &c.model,
                    c.allow_same_family || args.single_model,
                )?;
            }
        }
        let mut pool = Vec::new();
        for (pid, mdl) in &specs {
            let built = if pid == &provider_id && mdl == &model {
                Ok(provider.clone())
            } else {
                build_named_provider(pid, &args.script, cfg.api_key.as_deref()).await
            };
            match built {
                Ok(p) => pool.push(open_agent_harness::router::RouterCandidate {
                    provider_id: pid.clone(),
                    model: mdl.clone(),
                    provider: p,
                }),
                Err(e) => eprintln!(
                    "[oah] models: WARNING router candidate '{pid}:{mdl}' could not be built ({e}); dropped from the pool"
                ),
            }
        }
        if pool.is_empty() {
            return Err(anyhow!(
                "[models] mode = \"router\" but no candidate model could be built; fix the candidates or set mode back to \"manual\""
            ));
        }
        eprintln!(
            "[oah] models: router on — {} candidate(s): {}",
            pool.len(),
            pool.iter()
                .map(|c| format!("{}/{}", c.provider_id, c.model))
                .collect::<Vec<_>>()
                .join(", ")
        );
        Some(open_agent_harness::router::RouterPool {
            candidates: pool,
            budget_per_task: m.router_budget_per_task,
            // Outcome-fed routing: the aggregated run-outcome
            // ledger, loaded once at setup. An empty book (no
            // ledger yet) decides exactly as the catalogue alone.
            outcomes: Some(open_agent_harness::outcomes::OutcomeBook::load_default()),
        })
    } else {
        None
    };

    // Lifecycle hooks ([[hooks]]): validate event names now so a
    // typo is loud at startup; unknown events are dropped with a
    // warning, never fatal.
    let (hook_defs, hook_warnings) = cfg.hook_defs();
    for w in &hook_warnings {
        eprintln!("[oah] hooks: {w}");
    }
    if !hook_defs.is_empty() {
        eprintln!("[oah] hooks: {} configured", hook_defs.len());
    }
    let hooks = Arc::new(open_agent_harness::hooks::HookRunner::new(hook_defs));

    // [team]: resolve fail-closed (a zero cap or budget is a
    // startup error, never a silent default).
    let team_settings = cfg.team_settings()?;
    if let Some(t) = &team_settings {
        eprintln!(
            "[oah] teams: enabled (max {} agent(s){})",
            t.max_agents,
            t.default_agent_budget_tokens
                .map(|b| format!(", {b} tokens per agent"))
                .unwrap_or_default()
        );
    }

    Ok(Setup {
        provider,
        provider_id,
        model,
        registry: Arc::new(registry),
        agent_config,
        critic,
        fallback,
        router,
        hooks,
        eval_config: cfg
            .eval
            .as_ref()
            .map(|s| open_agent_harness::eval::EvalConfig {
                auto_eval: s.auto_eval,
                oae_path: s.oae_path.clone(),
            })
            .unwrap_or_default(),
        team: team_settings,
        sandbox,
        checkpoints_enabled: cfg.checkpoints.unwrap_or(true) && !args.no_checkpoints,
        scratchpad_enabled: cfg.scratchpad_enabled() || args.scratchpad,
        tool_index_enabled: cfg.tool_index_enabled() || args.tool_index,
        tool_index_path: None,
    })
}

/// Build a provider by id, outside the main setup path — used for
/// the `[models]` routing fallback and the chat `/model` command.
/// Mirrors `setup`'s construction: the fake provider runs the given
/// script (or the built-in demo script), real providers resolve
/// credentials through the same chain as the primary.
async fn build_named_provider(
    provider_id: &str,
    script: &Option<PathBuf>,
    cfg_api_key: Option<&str>,
) -> Result<Arc<dyn Provider>> {
    if provider_id == "fake" {
        let script_text = match script {
            Some(p) => std::fs::read_to_string(p)
                .with_context(|| format!("reading script {}", p.display()))?,
            None => DEMO_SCRIPT_JSON.to_string(),
        };
        return Ok(Arc::new(FakeProvider::from_json(&script_text)?));
    }
    let store = CredentialStore::load()?;
    let mut resolver = Resolver::new(store);
    let resolved = resolver.resolve(provider_id, cfg_api_key).await?;
    Ok(Arc::from(build_provider(
        provider_id,
        &ProviderConfig::new(),
        &resolved,
    )?))
}

fn make_agent(setup: &Setup, args: &RunArgs) -> Agent {
    let mut agent = Agent::new(
        setup.provider.clone(),
        setup.model.clone(),
        setup.registry.clone(),
        setup.agent_config.clone(),
    );
    // Tool-output index (toolindex.rs): callers that know the
    // session path (auto mode) stash it on the setup; every agent
    // built from the setup attaches the same index.
    agent.config.tool_index = setup.tool_index_path.clone();
    if let Some(cwd) = &args.cwd {
        agent.tool_ctx.cwd = cwd.clone();
    }
    agent.tool_ctx.sandbox = setup.sandbox.clone();
    if args.plan {
        // Plan mode: the loop refuses non-read-only calls itself;
        // the definition allowlist keeps mutating tools out of the
        // prompt, and the plan registry is the third layer (the
        // human-only list refuses them at the registry too).
        agent.config.plan_mode = true;
        agent.config.tool_allowlist = Some(
            open_agent_harness::agent::PLAN_MODE_TOOLS
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
        agent.tools = plan_registry(setup);
    }
    agent.critic = setup.critic.clone();
    agent.fallback = setup.fallback.clone();
    agent.router = setup.router.clone();
    agent.hooks = setup.hooks.clone();
    agent
}

/// The plan-mode registry: like `phase_registry`, every tool
/// outside the read-only set joins the human-only list, so a
/// mutating call that somehow reaches the registry is refused
/// there as well. (External tools are not carried over — plan
/// mode is built-in read-only tools only.)
fn plan_registry(setup: &Setup) -> Arc<ToolRegistry> {
    let mut reg = ToolRegistry::new(setup.registry.gate.clone());
    reg.human_only = setup.registry.human_only.clone();
    reg.result_max_chars = setup.registry.result_max_chars;
    reg.write_scope = setup.registry.write_scope.clone();
    for name in ALL_TOOLS {
        if !open_agent_harness::agent::PLAN_MODE_TOOLS.contains(name) {
            reg.human_only.push(name.to_string());
        }
    }
    Arc::new(reg)
}

fn trace_path(args: &RunArgs) -> Result<PathBuf> {
    if let Some(p) = &args.trace_out {
        return Ok(p.clone());
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = open_agent_harness::paths::data_dir()
        .ok_or_else(|| anyhow!("no data directory"))?
        .join("oah")
        .join("traces");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("trace-{ts}.json")))
}

fn print_outcome(
    outcome: &open_agent_harness::agent::RunOutcome,
    streamed: bool,
    budget_cost_usd: Option<f64>,
    elapsed: Option<std::time::Duration>,
) {
    if !streamed && !outcome.final_text.is_empty() {
        println!("{}", outcome.final_text);
    }
    if ui::err().rich {
        print_outcome_styled(outcome, budget_cost_usd, elapsed);
        return;
    }
    eprintln!(
        "\n[oah] stop: {} | steps: {} | tokens: {} in / {} out | cost: {} | compactions: {}",
        outcome.stop.as_str(),
        outcome.steps,
        outcome.usage.input_tokens,
        outcome.usage.output_tokens,
        outcome
            .cost_usd
            .map(|c| format!("${c:.4}"))
            .unwrap_or_else(|| "unknown".to_string()),
        outcome.compactions,
    );
    // A provider_error stop must say WHY — the bare label forces the
    // user to guess. The detail is the provider's own error text
    // (already body-capped by ensure_success).
    if let open_agent_harness::agent::AgentStop::ProviderError(detail) = &outcome.stop {
        eprintln!("[oah] provider error: {detail}");
    }
    // A provider_stop refused tool calls the response carried;
    // say so plainly (the same text is in the warnings below).
    if let open_agent_harness::agent::AgentStop::ProviderStop(detail) = &outcome.stop {
        eprintln!("[oah] provider stop: {detail}");
    }
    // A waiting_human stop must say WHAT the human should do —
    // the pause is only useful if the action is right there.
    if let Some(block) = &outcome.human_wait {
        eprintln!(
            "[oah] waiting on a human: {} (blocked command: {})",
            block.instructions, block.command
        );
    }
    // Token economics: the spent-vs-budget line at the end of every run.
    eprintln!(
        "[oah] spend: {}",
        outcome.spend_ledger.spent_vs_budget(budget_cost_usd)
    );
    // Model routing: when more than one model served the run, show
    // what each cost (an unknown price stays "cost unknown").
    if let Some(line) = outcome.spend_ledger.spend_by_model_line() {
        eprintln!("[oah] spend by model: {line}");
    }
    // Agent teams: per-agent spend, when member spend was rolled
    // into this run's ledger.
    if let Some(line) = outcome.spend_ledger.spend_by_agent_line() {
        eprintln!("[oah] spend by agent: {line}");
    }
    let cache = outcome.spend_ledger.cache_report(
        outcome
            .trace
            .meta
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        &outcome.trace.model,
    );
    if cache.read_tokens > 0 {
        eprintln!("[oah] cache: {}", cache.summary_line());
    }
    for w in &outcome.warnings {
        eprintln!("[oah] warning: {w}");
    }
    if let Some(review) = &outcome.critic_review {
        eprintln!("[oah] critic review:\n{review}");
    }
}

/// The rich (TTY) rendering of a run outcome: a provider-error
/// panel when the run died that way, then a summary panel —
/// stop chip, steps, humanized tokens/cost, duration, spend.
/// Same facts as the plain lines; only the dress differs.
fn print_outcome_styled(
    outcome: &open_agent_harness::agent::RunOutcome,
    budget_cost_usd: Option<f64>,
    elapsed: Option<std::time::Duration>,
) {
    use open_agent_harness::agent::AgentStop;
    let u = ui::err();
    if let AgentStop::ProviderError(detail) = &outcome.stop {
        let body = ui::wrap(detail, u.width.saturating_sub(6));
        eprintln!("\n{}", u.panel("provider error", &body, ui::Role::Danger));
    }
    let stop_role = match &outcome.stop {
        AgentStop::Completed => ui::Role::Success,
        AgentStop::ProviderError(_) | AgentStop::ProviderStop(_) | AgentStop::CircuitBreaker(_) => {
            ui::Role::Danger
        }
        _ => ui::Role::Warn,
    };
    let mut rows: Vec<(String, String)> = vec![
        (
            "stop".to_string(),
            u.chip(&outcome.stop.as_str().replace('_', " "), stop_role),
        ),
    ];
    if let Some(block) = &outcome.human_wait {
        rows.push((
            "waiting on".to_string(),
            format!("{} (blocked: {})", block.instructions, block.command),
        ));
    }
    rows.extend([
        ("steps".to_string(), format!("{}", outcome.steps)),
        (
            "tokens".to_string(),
            format!(
                "{} in {} {} out",
                ui::human_tokens(outcome.usage.input_tokens),
                u.paint(ui::Role::Faint, "·"),
                ui::human_tokens(outcome.usage.output_tokens)
            ),
        ),
        (
            "cost".to_string(),
            ui::human_cost(outcome.cost_usd),
        ),
    ]);
    if let Some(d) = elapsed {
        rows.push(("duration".to_string(), ui::human_duration(d)));
    }
    if outcome.compactions > 0 {
        rows.push(("compactions".to_string(), format!("{}", outcome.compactions)));
    }
    rows.push((
        "spend".to_string(),
        outcome.spend_ledger.spent_vs_budget(budget_cost_usd),
    ));
    if let Some(line) = outcome.spend_ledger.spend_by_model_line() {
        rows.push(("by model".to_string(), line));
    }
    if let Some(line) = outcome.spend_ledger.spend_by_agent_line() {
        rows.push(("by agent".to_string(), line));
    }
    let cache = outcome.spend_ledger.cache_report(
        outcome
            .trace
            .meta
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        &outcome.trace.model,
    );
    if cache.read_tokens > 0 {
        rows.push((
            "cache".to_string(),
            format!(
                "{} tokens read ({}{})",
                ui::human_tokens(cache.read_tokens),
                cache
                    .hit_pct
                    .map(|p| format!("{p:.0}% hit"))
                    .unwrap_or_else(|| "hit rate unknown".to_string()),
                cache
                    .estimated_saved_usd
                    .map(|s| format!(", saved {}", ui::human_cost(Some(s))))
                    .unwrap_or_default()
            ),
        ));
    }
    let mut body = u.kv(&rows);
    for w in &outcome.warnings {
        body.push(format!(
            "{} {}",
            u.mark(ui::Glyph::Warn, ui::Role::Warn),
            u.paint(ui::Role::Warn, w)
        ));
    }
    if let Some(review) = &outcome.critic_review {
        body.push(u.paint(ui::Role::Bold, "critic review:"));
        for line in review.lines() {
            body.push(format!("  {line}"));
        }
    }
    eprintln!("\n{}", u.panel("run summary", &body, ui::Role::Accent));
}

/// The startup banner for `run` / `chat`: one compact panel on
/// stderr — product + version, provider/model (or the router),
/// session, tool and skill counts. Rich-only: when stderr is
/// not a TTY this prints nothing and the legacy lines (chat) or
/// silence (run) are exactly as before.
fn print_banner(setup: &Setup, session_path: &std::path::Path, chat: bool) {
    let u = ui::err();
    if !u.rich {
        return;
    }
    let model_line = match &setup.router {
        Some(pool) => format!(
            "auto-routing {} {} candidate models",
            u.glyph(ui::Glyph::Dot),
            pool.candidates.len()
        ),
        None => format!("{} / {}", setup.provider_id, setup.model),
    };
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let user_skills = open_agent_harness::auth::config_dir()
        .map(|d| d.join("skills"))
        .ok();
    let n_skills = SkillCatalog::discover_all(
        &root,
        user_skills.as_deref(),
        dirs::home_dir().as_deref(),
    )
    .skills
    .len();
    let mut rows: Vec<(String, String)> = vec![
        ("model".to_string(), model_line),
        (
            "session".to_string(),
            ui::truncate_middle(&session_path.display().to_string(), 52),
        ),
        (
            "tools".to_string(),
            format!(
                "{} ({} external)",
                setup.registry.defs().len(),
                setup.registry.external_names().len()
            ),
        ),
        ("skills".to_string(), format!("{n_skills} discovered")),
    ];
    if chat {
        rows.push((
            "chat".to_string(),
            "/model <provider>:<model> switches · /exit quits".to_string(),
        ));
    }
    let body = u.kv(&rows);
    eprintln!(
        "{}",
        u.panel(
            &format!("oah · OpenAgentHarness v{}", env!("CARGO_PKG_VERSION")),
            &body,
            ui::Role::Accent
        )
    );
}

// ---------------- commands ----------------

/// Chat only: after a run that routing switched to the fallback,
/// keep later turns on the fallback — the switch is sticky for the
/// session — and say so. (A provider-error switch already finished
/// the turn on the fallback; a critic-rejection switch takes effect
/// from the next turn.)
fn apply_sticky_switch(agent: &mut Agent, outcome: &open_agent_harness::agent::RunOutcome) {
    if agent.router.is_some() {
        // Router mode re-decides every turn, so a fallback switch
        // lasts only for the turn that triggered it — it must not
        // become the session's model behind the router's back.
        return;
    }
    if outcome.model_switched.is_some() {
        if let Some((p, m)) = agent.fallback.take() {
            agent.provider = p;
            agent.model = m;
            eprintln!(
                "[oah] chat: routing switched this session to the fallback model; later turns stay on it"
            );
        }
    }
}

/// Chat, router mode: decide this turn's model and point the agent
/// at it, seeding the decision so the turn's run records it (the
/// agent's own router step is skipped when a decision is seeded).
/// A manual pin (from `/model`) wins and is recorded as a manual
/// decision. In manual mode this only clears last turn's seeded
/// decision — a stale record must never land in a new turn's trace.
fn prepare_chat_turn(
    agent: &mut Agent,
    pool: Option<&open_agent_harness::router::RouterPool>,
    pin: Option<&(String, String)>,
    line: &str,
    messages: &[Message],
) {
    agent.config.model_decision = None;
    let Some(pool) = pool else { return };
    if pool.candidates.is_empty() {
        return;
    }
    let prompt_tokens = open_agent_harness::types::estimate_tokens(messages);
    if let Some((pid, mdl)) = pin {
        let class = open_agent_harness::router::classify(line, prompt_tokens).class;
        agent.config.model_decision =
            Some(open_agent_harness::router::manual_decision(pid, mdl, class));
        return;
    }
    if let Some(decision) = open_agent_harness::router::decide_with_outcomes(
        line,
        prompt_tokens,
        &pool.specs(),
        pool.budget_per_task,
        pool.outcomes.as_ref(),
    ) {
        if let Some(p) = pool.provider_for(&decision.chosen_provider, &decision.chosen_model) {
            agent.provider = p;
            agent.model = decision.chosen_model.clone();
        }
        agent.config.model_decision = Some(decision);
    }
}

/// Resolve the session file for `oah agents`: the one given, or
/// the most recently modified session in the sessions dir.
fn resolve_session_path(session: Option<PathBuf>) -> Result<PathBuf> {
    let session_path = match session {
        Some(p) => p,
        None => {
            let dir = session::sessions_dir()?;
            let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
                .with_context(|| format!("reading sessions dir {}", dir.display()))?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().map(|e| e == "jsonl").unwrap_or(false))
                .collect();
            files.sort_by_key(|p| {
                std::fs::metadata(p)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
            });
            files
                .last()
                .cloned()
                .ok_or_else(|| anyhow!("no sessions found in {}", dir.display()))?
        }
    };
    if !session_path.exists() {
        return Err(anyhow!(
            "session file not found: {}",
            session_path.display()
        ));
    }
    Ok(session_path)
}

/// `oah agents [--session <file>]`: inspect a session's agent
/// team from its persisted files (roster, task board, blackboard).
/// Read-only — no model calls, nothing is resumed or mutated.
/// With `--clean`: remove finished agents' git worktrees
/// (see `team::clean_worktrees` for the refusal/branch rules).
fn cmd_agents(
    session: Option<PathBuf>,
    clean: bool,
    provision: Option<String>,
) -> Result<i32> {
    let session_path = resolve_session_path(session)?;
    let team_dir = open_agent_harness::team::team_dir_for_session(&session_path);
    if !team_dir.join("team.json").exists() {
        println!(
            "no agent team was recorded for session {}",
            session_path.display()
        );
        return Ok(0);
    }
    if clean {
        for line in open_agent_harness::team::clean_worktrees(&team_dir)? {
            println!("{line}");
        }
        return Ok(0);
    }
    let files = open_agent_harness::team::load_team_files(&team_dir)?;
    if let Some(name) = &provision {
        let Some(agent) = files.agents.iter().find(|a| &a.name == name) else {
            println!("no team agent named '{name}' in session {}", files.session_id);
            return Ok(0);
        };
        match &agent.provisioning {
            Some(p) => {
                println!("provisioning for '{name}' (session {}):", files.session_id);
                print!("{}", p.render_full());
                println!();
            }
            None => println!(
                "no provisioning recorded for '{name}' (the agent was registered before provisioning existed, or its record is incomplete)"
            ),
        }
        return Ok(0);
    }
    let u = ui::out();
    if u.rich {
        println!(
            "{}",
            u.rule(Some(&format!(
                "team · session {}",
                files.session_id
            )))
        );
        if files.agents.is_empty() {
            println!("{}", u.paint(ui::Role::Dim, "roster: no agents"));
        } else {
            let rows: Vec<Vec<String>> = files
                .agents
                .iter()
                .map(|a| {
                    let state = a.state.as_str();
                    let state_cell = match state {
                        "running" | "working" => u.paint(ui::Role::Accent, state),
                        "done" | "completed" | "idle" => {
                            u.paint(ui::Role::Success, state)
                        }
                        "failed" | "stopped" => u.paint(ui::Role::Danger, state),
                        _ => state.to_string(),
                    };
                    vec![
                        a.name.clone(),
                        state_cell,
                        format!("{}/{}", a.provider, a.model),
                        format!("{}", a.steps),
                        ui::human_tokens(a.input_tokens + a.output_tokens),
                        ui::human_cost(a.cost_usd),
                    ]
                })
                .collect();
            println!(
                "{}",
                u.table(&["agent", "state", "model", "steps", "tokens", "cost"], &rows)
            );
        }
        if files.board.is_empty() {
            println!("\n{}", u.paint(ui::Role::Dim, "task board: no tasks"));
        } else {
            println!("\n{}", u.rule(Some("task board")));
            let rows: Vec<Vec<String>> = files
                .board
                .iter()
                .map(|t| {
                    let status = t.status.as_str();
                    let status_cell = match status {
                        "done" => u.paint(ui::Role::Success, status),
                        "claimed" | "in_progress" | "in progress" => {
                            u.paint(ui::Role::Accent, status)
                        }
                        "blocked" => u.paint(ui::Role::Danger, status),
                        _ => status.to_string(),
                    };
                    let waits = if !t.blocked_by_list.is_empty() {
                        t.blocked_by_list
                            .iter()
                            .map(|d| format!("#{d}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    } else {
                        t.blocked_by.clone().unwrap_or_default()
                    };
                    vec![
                        format!("#{}", t.id),
                        status_cell,
                        t.title.clone(),
                        t.owner.clone().unwrap_or_default(),
                        waits,
                    ]
                })
                .collect();
            println!(
                "{}",
                u.table(&["#", "status", "title", "owner", "waits on"], &rows)
            );
        }
        if files.blackboard.is_empty() {
            println!("\n{}", u.paint(ui::Role::Dim, "blackboard: empty"));
        } else {
            println!(
                "\n{}",
                u.rule(Some(&format!(
                    "blackboard · {} key(s)",
                    files.blackboard.len()
                )))
            );
            for (k, e) in &files.blackboard {
                let first = e.value.lines().next().unwrap_or("");
                println!(
                    "  {} {} {}",
                    u.paint(ui::Role::Bold, k),
                    u.paint(ui::Role::Faint, &format!("(by {})", e.writer)),
                    open_agent_harness::team::preview(first, 120)
                );
            }
        }
        return Ok(0);
    }
    println!("session: {}", session_path.display());
    println!(
        "{}",
        open_agent_harness::team::render_roster(&files.session_id, &files.agents)
    );
    println!("{}", open_agent_harness::team::render_board(&files.board));
    if files.blackboard.is_empty() {
        println!("blackboard: empty");
    } else {
        println!("blackboard ({} keys):", files.blackboard.len());
        for (k, e) in &files.blackboard {
            let first = e.value.lines().next().unwrap_or("");
            println!(
                "- {k} (by {}): {}",
                e.writer,
                open_agent_harness::team::preview(first, 120)
            );
        }
    }
    Ok(0)
}

/// `oah route "<task>"`: the router's dry run. Prints the
/// classification, the ranked candidates with fit/cost (or
/// "unknown"), and the pick + reason. Builds no providers, runs
/// nothing, calls no model — it reads only the config + catalogue.
fn cmd_route(task: &str) -> Result<i32> {
    use open_agent_harness::router;
    let cfg = open_agent_harness::config::load()?;
    if let Some(m) = &cfg.models {
        m.validate_mode()?;
    }
    let mut specs = match &cfg.models {
        Some(m) => m.pool_specs()?,
        None => Vec::new(),
    };
    if specs.is_empty() {
        if let (Some(p), Some(m)) = (&cfg.provider, &cfg.model) {
            specs.push((p.clone(), m.clone()));
        }
    }
    if specs.is_empty() {
        eprintln!(
            "oah route: no candidate pool configured. Add [models] candidates (or primary/fallback) to oah.toml, e.g.\n\n[models]\nmode = \"router\"\ncandidates = [\"anthropic:claude-sonnet-4-5\", \"openai:gpt-5-mini\"]"
        );
        return Ok(1);
    }
    let candidates: Vec<router::Candidate> = specs
        .iter()
        .map(|(p, m)| router::Candidate { provider: p.clone(), model: m.clone() })
        .collect();
    let budget = cfg.models.as_ref().and_then(|m| m.router_budget_per_task);
    let prompt_tokens = open_agent_harness::types::estimate_text_tokens(task);
    let classification = router::classify(task, prompt_tokens);
    // The dry run shows what a real run would decide, outcome
    // history included (each candidate's line carries its
    // evidence when the ledger has any).
    let book = open_agent_harness::outcomes::OutcomeBook::load_default();
    let Some(decision) =
        router::decide_with_outcomes(task, prompt_tokens, &candidates, budget, Some(&book))
    else {
        eprintln!("oah route: no decision (empty pool)");
        return Ok(1);
    };
    println!("task: {task}");
    println!(
        "class: {} ({})",
        classification.class.as_str(),
        classification.signals.join("; ")
    );
    if let Some(b) = budget {
        println!("router budget per task: ${b:.4}");
    }
    println!("candidates (best first):");
    for (i, c) in decision.candidates.iter().enumerate() {
        let marker = if c.provider == decision.chosen_provider && c.model == decision.chosen_model {
            " <- pick"
        } else {
            ""
        };
        println!("  {}. {}{}", i + 1, c.summary_line(), marker);
    }
    println!("pick: {}/{}", decision.chosen_provider, decision.chosen_model);
    println!("reason: {}", decision.reason);
    if decision.over_budget {
        println!("note: OVER the configured router budget — see the reason");
    }
    Ok(0)
}

async fn cmd_run(mut args: RunArgs, interactive: bool) -> Result<i32> {
    // `--until-done`: hand the task to the autonomous driver
    // (`oah auto`) instead of running one agent pass. The run's
    // provider/model/budget/session flags carry over.
    if args.until_done {
        let Some(task) = args.task.clone() else {
            return Err(anyhow!(
                "`oah run --until-done` needs a task: oah run --until-done \"your task\""
            ));
        };
        return cmd_auto(AutoArgs {
            task: Some(task),
            check: None,
            max_rounds: None,
            max_attempts: None,
            max_wall_secs: None,
            provider: args.provider.clone(),
            model: args.model.clone(),
            max_steps: args.max_steps,
            budget_tokens: args.budget_tokens,
            budget_cost: args.budget_cost,
            session: args.session.clone(),
            resume: None,
            trace_out: args.trace_out.clone(),
            cwd: args.cwd.clone(),
            script: args.script.clone(),
            single_model: args.single_model,
            approve_all: args.approve_all,
            no_tool_index: false,
        })
        .await;
    }
    // `--resume <n>`: a bare number names a session from the
    // `oah sessions` list; an existing path always wins, and
    // anything else passes through to the usual read error.
    if let Some(resume) = &args.resume {
        args.resume = Some(session::resolve_resume_arg(resume)?);
    }
    let setup = setup(&args, interactive).await?;
    let mut agent = make_agent(&setup, &args);
    // Human waits: chat is the one front with a human at the
    // terminal, so it is the one that gets a wait prompter.
    // `oah run` deliberately does not — a blocked step pauses
    // the run as waiting_human instead of hanging (see
    // humanwait.rs).
    if interactive {
        agent.human_wait = Some(Arc::new(TerminalWaitPrompter));
    }
    let session_path = match args.session.clone().or_else(|| args.resume.clone()) {
        Some(p) => p,
        None => session::default_session_path()?,
    };
    // Session scratchpad (scratchpad.rs): the file lives beside
    // the session file, so this is the first moment its path is
    // known. Attaching it here covers run, chat and resume alike —
    // a resumed session reattaches to the same file and finds the
    // notes exactly as they were left.
    if setup.scratchpad_enabled {
        let path = open_agent_harness::scratchpad::path_for_session(&session_path);
        eprintln!(
            "[oah] scratchpad: {} — its contents ride in the prompt at every step; the agent rewrites them as it works",
            path.display()
        );
        agent.config.scratchpad = Some(path);
    }
    // Tool-output index (toolindex.rs): same derivation — the
    // store lives beside the session file, so a resumed session
    // reattaches to the same index.
    if setup.tool_index_enabled {
        let path = open_agent_harness::toolindex::path_for_session(&session_path);
        eprintln!(
            "[oah] tool index: {} — tool results are indexed as they land; the agent searches them with search_outputs",
            path.display()
        );
        agent.config.tool_index = Some(path);
    }
    let mut writer = SessionWriter::create(&session_path)?;
    // Agent teams ([team] enabled = true): the team belongs to
    // this session, and its dir sits beside the session file, so
    // `oah agents --session <file>` can inspect it later. Members
    // spawned during the run or chat register there.
    let team: Option<Arc<open_agent_harness::team::Team>> = match &setup.team {
        Some(settings) => {
            let dir = open_agent_harness::team::team_dir_for_session(&session_path);
            let session_id = session_path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "session".to_string());
            let graph_dir = open_agent_harness::graph::default_dir().ok();
            let t = open_agent_harness::team::Team::create(
                session_id,
                dir,
                settings.clone(),
                agent.depth,
                graph_dir,
                agent.tool_ctx.cwd.clone(),
            )?;
            eprintln!("[oah] teams: team dir {}", t.dir.display());
            Some(t)
        }
        None => None,
    };
    agent.team = team.clone();
    // File checkpoints (on by default): one store per session,
    // attached to the tool context so the registry snapshots
    // pre-edit bytes before write/edit calls. A checkpoint is
    // begun before the run (below) and before each chat turn.
    let checkpoint_store = if setup.checkpoints_enabled {
        let store = attach_checkpoint_store(&session_path);
        if let Some(s) = &store {
            agent.tool_ctx.checkpoints = Some(s.clone());
        }
        store
    } else {
        None
    };
    let mut messages = Vec::new();
    if let Some(resume) = &args.resume {
        messages = session::load_messages(resume)?;
        eprintln!("[oah] resumed {} messages from {}", messages.len(), resume.display());
        // A session paused on a human action surfaces the
        // pending wait before anything else runs: the human
        // does their part, the blocked step is retried, and
        // only then does the run continue.
        if let Some(block) = session::pending_human_wait(resume) {
            if let Some(code) =
                resolve_pending_wait(&block, interactive, &agent, &mut writer, &mut messages)
                    .await
            {
                return Ok(code);
            }
        } else if let Some(interrupted) = session::interrupted_tail(resume) {
            // The session ended mid-turn: the last recorded
            // action has no recorded result and may have
            // already run before the crash. Warn the human,
            // record the finding, and hand the model the
            // unknown outcome as context — resuming must not
            // silently replay or re-run it. (A pending human
            // wait above is the known paused state and owns
            // its resume; this is the unknown one.)
            eprintln!("{}", interrupted.warning());
            let note = interrupted.context_message();
            let _ = writer.write_event(&interrupted.event());
            let _ = writer.write_event(&SessionEvent::Message {
                message: note.clone(),
            });
            messages.push(note);
        }
    }
    if interactive {
        // chat REPL
        if ui::err().rich {
            print_banner(&setup, &session_path, true);
        } else if let Some(pool) = &setup.router {
            eprintln!(
                "[oah] chat with auto-routing ({} candidate models) — the router picks per turn; /model <provider>:<model> pins a model, /exit quits. Session: {}",
                pool.candidates.len(),
                session_path.display()
            );
        } else {
            eprintln!(
                "[oah] chat with {} / {} — /model <provider>:<model> switches model, /exit quits. Session: {}",
                setup.provider_id,
                setup.model,
                session_path.display()
            );
        }
        // Router mode: a `/model` pin wins over the router until
        // changed; each pinned turn is recorded as a manual decision.
        let mut manual_pin: Option<(String, String)> = None;
        // Plan mode (chat): toggled by /plan; starts from --plan.
        let mut plan_on = args.plan;
        if plan_on {
            eprintln!("[oah] plan mode ON (--plan) — /plan off resumes normal work");
        }
        eprintln!("[oah] /plan toggles plan mode; /rewind lists this session's file checkpoints; /auto <task> runs a task autonomously until done");
        if let Some(n) = session::session_number(&session_path) {
            eprintln!("[oah] this is session #{n} — resume it later with: oah sessions resume {n}");
        }
        // Agent teams: the chat focus. When set, plain lines go to
        // that agent as follow-ups instead of to the lead. Focus
        // is a chat-UI concept only — it changes no permissions.
        let mut focus: Option<String> = None;
        if team.is_some() {
            eprintln!(
                "[oah] teams on — /agents lists the team, /focus <name> talks to an agent, /ask <name> <q> asks one, /board shows the task board, /teamstop <name> stops one"
            );
        }
        // Read the REPL's input one line at a time, taking the
        // stdin lock per line and releasing it before the line
        // is processed: a turn may need stdin itself mid-turn
        // (the human-wait panel reads the human's answer), and a
        // lock held across the turn deadlocks that read. The
        // std stdin buffer is global, so type-ahead survives
        // the unlock between lines.
        let stdin = std::io::stdin();
        let mut next_line = move || -> Option<String> {
            use std::io::BufRead as _;
            let mut lock = stdin.lock();
            let mut buf = String::new();
            match lock.read_line(&mut buf) {
                Ok(0) | Err(_) => None,
                Ok(_) => {
                    while buf.ends_with('\n') || buf.ends_with('\r') {
                        buf.pop();
                    }
                    Some(buf)
                }
            }
        };
        // The chat path keeps only the last turn's trace (each turn
        // is a full run over the accumulated messages) and writes it
        // at exit, so a chat session is gradable like a run.
        let mut last_trace: Option<Trace> = None;
        if let Some(first) = &args.task {
            if let Some(store) = &checkpoint_store {
                begin_checkpoint(store, first, &agent.tool_ctx.cwd.clone(), messages.len());
            }
            messages.push(Message::user_text(first.clone()));
            prepare_chat_turn(
                &mut agent,
                setup.router.as_ref(),
                manual_pin.as_ref(),
                first,
                &messages,
            );
            let mut events = PrintEvents::new();
            let run_started = std::time::Instant::now();
            let mut outcome = agent
                .run("chat", messages.clone(), Some(&mut writer), &mut events)
                .await?;
            print_outcome(&outcome, events.streamed, setup.agent_config.cost_budget_usd, Some(run_started.elapsed()));
            apply_sticky_switch(&mut agent, &outcome);
            messages = outcome.messages.clone();
            if let Some(team) = &team {
                if let Some(span) = team.collect_span() {
                    outcome.trace.spans.push(span);
                }
            }
            last_trace = Some(outcome.trace);
        }
        loop {
            if ui::err().rich {
                let u = ui::err();
                let who = match &focus {
                    Some(f) => f.clone(),
                    None => format!("oah · {}", agent.model),
                };
                eprint!("\n{} ", u.paint(ui::Role::Accent, &format!("{who} ›")));
            } else {
                match &focus {
                    Some(f) => eprint!("\n[{f}]> "),
                    None => eprint!("\n> "),
                }
            }
            let _ = std::io::stderr().flush();
            let line = match next_line() {
                Some(l) => l,
                None => break,
            };
            let line = line.trim().to_string();
            if line.is_empty() {
                continue;
            }
            if line == "/exit" || line == "/quit" {
                break;
            }
            // Grilling: /grill <topic> settles a decision tree
            // frontier by frontier and writes a BuildContract.
            if let Some(topic) = line.strip_prefix("/grill") {
                let topic = topic.trim();
                if topic.is_empty() {
                    eprintln!("[oah] usage: /grill <topic>");
                    continue;
                }
                if let Err(e) = run_grill(&mut agent, &mut writer, &mut next_line, topic).await {
                    eprintln!("[oah] grill: {e}");
                }
                continue;
            }
            // Agent-team commands: /agents, /board, /focus, /ask,
            // /teamstop (parsed in team.rs; anything else falls
            // through to the normal handling below).
            match open_agent_harness::team::parse_chat_command(&line) {
                open_agent_harness::team::ChatCommand::NotTeam => {}
                cmd => {
                    let Some(team) = &team else {
                        eprintln!("[oah] teams are off — set [team] enabled = true in oah.toml to use team commands");
                        continue;
                    };
                    match cmd {
                        open_agent_harness::team::ChatCommand::Agents(name) => {
                            match name {
                                None => eprintln!("[oah] {}", team.roster_text()),
                                Some(n) => match team.snapshot(&n) {
                                    Some(snap) => match &snap.provisioning {
                                        Some(p) => eprintln!(
                                            "[oah] provisioning for {n}:\n{}",
                                            p.render_full()
                                        ),
                                        None => eprintln!(
                                            "[oah] {n}: no provisioning recorded for this agent"
                                        ),
                                    },
                                    None => eprintln!(
                                        "[oah] /agents: no team agent named '{n}' (see /agents)"
                                    ),
                                },
                            }
                        }
                        open_agent_harness::team::ChatCommand::Board => {
                            eprintln!("[oah] {}", team.board_text());
                        }
                        open_agent_harness::team::ChatCommand::Focus(name) => {
                            if name == "lead" || name == "main" {
                                focus = None;
                                eprintln!("[oah] focus: lead — your messages go to the lead agent");
                            } else if team.snapshot(&name).is_some() {
                                eprintln!("[oah] focus: {name} — your messages go to {name} as follow-ups (/focus lead returns)");
                                focus = Some(name);
                            } else {
                                eprintln!("[oah] focus: no team agent named '{name}' (see /agents)");
                            }
                        }
                        open_agent_harness::team::ChatCommand::Ask { name, question } => {
                            match agent.team_ask(team, "user", &name, &question, 120).await {
                                Ok(reply) => println!("{name}: {reply}"),
                                Err(e) => eprintln!("[oah] ask: {e}"),
                            }
                        }
                        open_agent_harness::team::ChatCommand::TeamStop(name) => {
                            match team.request_stop("user", &name) {
                                Ok(s) => eprintln!("[oah] {s}"),
                                Err(e) => eprintln!("[oah] teamstop: {e}"),
                            }
                            if focus.as_deref() == Some(name.as_str()) {
                                focus = None;
                            }
                        }
                        open_agent_harness::team::ChatCommand::NotTeam => unreachable!(),
                    }
                    continue;
                }
            }
            // Focused on a team agent: the line is a follow-up to
            // that agent, not a lead turn. An idle agent resumes
            // and its answer prints when its run ends; a working
            // agent gets the message at its next step boundary.
            if let (Some(team), Some(fname)) = (&team, &focus) {
                let fname = fname.clone();
                let was_running = team.is_running(&fname);
                let msg = open_agent_harness::team::TeamMessage::new(
                    "user",
                    &fname,
                    open_agent_harness::team::MessageKind::FollowUp,
                    line.clone(),
                );
                match team.deliver(msg) {
                    Ok(_) => {
                        if was_running {
                            eprintln!("[oah] queued for {fname} (still working — it lands at their next step boundary)");
                        } else {
                            match agent.launch_member(team, &fname) {
                                Ok(_) => {
                                    if let Some(snap) = team.wait_idle(&fname).await {
                                        let reply = team
                                            .bb_read(&format!("result:{fname}"))
                                            .map(|e| e.value)
                                            .filter(|v| !v.trim().is_empty())
                                            .unwrap_or_else(|| snap.last_result.clone());
                                        if !reply.is_empty() {
                                            println!("{reply}");
                                        }
                                        eprintln!(
                                            "[oah] {fname}: {} ({} tokens)",
                                            snap.state.as_str(),
                                            snap.input_tokens + snap.output_tokens
                                        );
                                    }
                                }
                                Err(e) => {
                                    eprintln!("[oah] focus: could not resume {fname}: {e}")
                                }
                            }
                        }
                    }
                    Err(e) => eprintln!("[oah] focus: {e}"),
                }
                continue;
            }
            if line == "/auto" || line.starts_with("/auto ") {
                let task = line.strip_prefix("/auto").unwrap_or("").trim().to_string();
                if task.is_empty() {
                    eprintln!("[oah] usage: /auto <task> — hand a task to the autonomous driver (oah auto): it plans, spawns parallel subagents, retries/replans, and verifies, stopping only when done, blocked on you, or capped");
                    continue;
                }
                eprintln!("[oah] /auto: handing the task to the autonomous driver (it runs in its own session; this chat's session is untouched)");
                let auto_args = AutoArgs {
                    task: Some(task),
                    check: None,
                    max_rounds: None,
                    max_attempts: None,
                    max_wall_secs: None,
                    provider: args.provider.clone(),
                    model: args.model.clone(),
                    max_steps: args.max_steps,
                    budget_tokens: args.budget_tokens,
                    budget_cost: args.budget_cost,
                    session: None,
                    resume: None,
                    trace_out: None,
                    cwd: args.cwd.clone(),
                    script: args.script.clone(),
                    single_model: args.single_model,
                    approve_all: args.approve_all,
                    no_tool_index: false,
                };
                match cmd_auto(auto_args).await {
                    Ok(code) => {
                        eprintln!("[oah] /auto finished (exit {code}) — its summary is above")
                    }
                    Err(e) => eprintln!("[oah] /auto failed to run: {e}"),
                }
                continue;
            }
            if line == "/plan" || line.starts_with("/plan ") {
                let arg = line.strip_prefix("/plan").unwrap_or("").trim();
                let target = match arg {
                    "" => !plan_on,
                    "on" => true,
                    "off" => false,
                    _ => {
                        eprintln!("[oah] usage: /plan [on|off]");
                        continue;
                    }
                };
                plan_on = target;
                if plan_on {
                    agent.config.plan_mode = true;
                    agent.config.tool_allowlist = Some(
                        open_agent_harness::agent::PLAN_MODE_TOOLS
                            .iter()
                            .map(|s| s.to_string())
                            .collect(),
                    );
                    agent.tools = plan_registry(&setup);
                    eprintln!("[oah] plan mode ON — read-only exploration; turns end with a plan and change nothing. /plan off resumes normal work.");
                } else {
                    agent.config.plan_mode = false;
                    agent.config.tool_allowlist = setup.agent_config.tool_allowlist.clone();
                    agent.tools = setup.registry.clone();
                    eprintln!("[oah] plan mode OFF");
                }
                continue;
            }
            if line == "/rewind" || line.starts_with("/rewind ") {
                let Some(store) = &checkpoint_store else {
                    eprintln!("[oah] rewind: checkpoints are disabled for this session");
                    continue;
                };
                let arg = line.strip_prefix("/rewind").unwrap_or("").trim().to_string();
                let Ok(guard) = store.lock() else {
                    eprintln!("[oah] rewind: checkpoint store is busy");
                    continue;
                };
                let metas = guard.list().unwrap_or_default();
                if arg.is_empty() {
                    if metas.is_empty() {
                        eprintln!("[oah] rewind: no checkpoints yet — one is taken before each turn");
                    } else {
                        eprintln!("[oah] checkpoints (newest last):");
                        for (i, m) in metas.iter().enumerate() {
                            eprintln!(
                                "  {}: {} — {} file(s) — {}",
                                i + 1,
                                m.id,
                                m.files,
                                ui::truncate(&m.label, 60)
                            );
                        }
                        eprintln!("[oah] /rewind <n|id> restores files AND truncates the conversation to that turn");
                    }
                    continue;
                }
                let target = metas
                    .iter()
                    .find(|m| m.id == arg)
                    .or_else(|| {
                        let hits: Vec<_> = metas.iter().filter(|m| m.id.starts_with(&arg)).collect();
                        if hits.len() == 1 {
                            Some(hits[0])
                        } else {
                            None
                        }
                    })
                    .or_else(|| {
                        arg.parse::<usize>()
                            .ok()
                            .and_then(|n| metas.get(n.wrapping_sub(1)))
                    });
                let Some(meta) = target else {
                    eprintln!("[oah] rewind: no checkpoint matches '{arg}' (see /rewind)");
                    continue;
                };
                let (id, keep) = (meta.id.clone(), meta.message_count);
                match guard.restore(&id) {
                    Ok(report) => {
                        drop(guard);
                        messages.truncate(keep);
                        let _ = writer.write_event(
                            &open_agent_harness::session::SessionEvent::Rewind {
                                checkpoint_id: id.clone(),
                                keep_messages: keep,
                            },
                        );
                        eprintln!(
                            "[oah] rewound to {id}: {} file(s) restored, {} created file(s) deleted, conversation truncated to {keep} message(s)",
                            report.restored.len(),
                            report.deleted.len()
                        );
                        for f in &report.unrestored {
                            eprintln!("[oah] rewind: NOT restored: {f}");
                        }
                        eprintln!("[oah] note: shell-command changes are not tracked and were not rewound");
                    }
                    Err(e) => eprintln!("[oah] rewind: {e}"),
                }
                continue;
            }
            if line == "/model" {
                eprintln!("[oah] current model: {} / {}", agent.provider.id(), agent.model);
                continue;
            }
            if let Some(spec_str) = line.strip_prefix("/model ") {
                // Manual mid-session switch: parse
                // "<provider>:<model>", build that provider through
                // the same credential chain, and swap it in. The
                // configured routing fallback (if any) is kept.
                match open_agent_harness::config::parse_model_spec(spec_str.trim()) {
                    Ok((pid, m)) => {
                        match build_named_provider(&pid, &args.script, None).await {
                            Ok(p) => {
                                agent.provider = p;
                                agent.model = m.clone();
                                manual_pin = Some((pid.clone(), m.clone()));
                                eprintln!("[oah] model switched to {pid} / {m}");
                            }
                            Err(e) => {
                                eprintln!("[oah] /model: could not build provider '{pid}': {e}")
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("[oah] /model: {e} (usage: /model <provider>:<model>)")
                    }
                }
                continue;
            }
            if let Some(store) = &checkpoint_store {
                begin_checkpoint(store, &line, &agent.tool_ctx.cwd.clone(), messages.len());
            }
            messages.push(Message::user_text(line.clone()));
            prepare_chat_turn(
                &mut agent,
                setup.router.as_ref(),
                manual_pin.as_ref(),
                &line,
                &messages,
            );
            let mut events = PrintEvents::new();
            let run_started = std::time::Instant::now();
            match agent
                .run("chat", messages.clone(), Some(&mut writer), &mut events)
                .await
            {
                Ok(mut outcome) => {
                    print_outcome(&outcome, events.streamed, setup.agent_config.cost_budget_usd, Some(run_started.elapsed()));
                    apply_sticky_switch(&mut agent, &outcome);
                    messages = outcome.messages.clone();
                    if let Some(team) = &team {
                        if let Some(span) = team.collect_span() {
                            outcome.trace.spans.push(span);
                        }
                    }
                    last_trace = Some(outcome.trace);
                }
                Err(e) => eprintln!("[oah] error: {e}"),
            }
        }
        // Leaving chat: stop the team (bounded wait), and fold any
        // remaining team spans into the session's trace.
        if let Some(team) = &team {
            team.stop_all("user");
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                team.wait_all_idle(),
            )
            .await;
            if let Some(span) = team.collect_span() {
                if let Some(trace) = &mut last_trace {
                    trace.spans.push(span);
                }
            }
        }
        if let Some(trace) = last_trace {
            let tp = trace_path(&args)?;
            std::fs::write(&tp, trace.to_json())?;
            eprintln!("[oah] trace (OpenAgentEval format): {}", tp.display());
            record_run_in_graph_and_memory(&trace, &session_path);
            capture_lessons(&trace, None);
            capture_outcome(&trace, None);
            capture_artifact(&trace, None, Vec::new());
        }
        return Ok(0);
    }
    print_banner(&setup, &session_path, false);
    let task = args
        .task
        .clone()
        .ok_or_else(|| anyhow!("`oah run` needs a task: oah run \"your task\""))?;
    if let Some(store) = &checkpoint_store {
        begin_checkpoint(store, &task, &agent.tool_ctx.cwd.clone(), messages.len());
    }
    messages.push(Message::user_text(task.clone()));
    let mut events = PrintEvents::new();
    let run_started = std::time::Instant::now();
    let mut outcome = agent
        .run(&task, messages, Some(&mut writer), &mut events)
        .await?;
    // Agent teams: the run is not over until the team is — wait
    // for members (their own budgets bound the wait), then roll
    // their traces and spend into the lead's record before it is
    // written or graded, so the exported trace and the eval see
    // the whole team's work.
    if let Some(team) = &team {
        rollup_team_outcome(team, &mut outcome).await;
    }
    let tp = trace_path(&args)?;
    std::fs::write(&tp, outcome.trace.to_json())?;
    print_outcome(&outcome, events.streamed, setup.agent_config.cost_budget_usd, Some(run_started.elapsed()));
    eprintln!("[oah] session: {}", session_path.display());
    // A paused run says how to unpause it, right where the user
    // is looking — the action, then the resume command.
    if let Some(block) = &outcome.human_wait {
        match session::session_number(&session_path) {
            Some(n) => eprintln!(
                "[oah] paused, not failed — after you run `{}` in your terminal, resume with: oah sessions resume {n}",
                block.instructions
            ),
            None => eprintln!(
                "[oah] paused, not failed — after you run `{}` in your terminal, resume with: oah chat --resume {}",
                block.instructions,
                session_path.display()
            ),
        }
    }
    eprintln!("[oah] trace (OpenAgentEval format): {}", tp.display());
    // Memory + knowledge graph: record this run, then append a memory
    // for the next run to recall. Best-effort (see the helper).
    record_run_in_graph_and_memory(&outcome.trace, &session_path);
    // --eval (or [eval] auto_eval): grade the run's own trace with
    // OpenAgentEval, append the eval span, and re-write the trace so
    // the grade is visible in the exported file. The eval never grades
    // its own span: it is appended after grading.
    let mut eval_failed = false;
    let mut eval_verdict: Option<open_agent_harness::eval::EvalVerdict> = None;
    if args.eval || setup.eval_config.auto_eval {
        let runner = EvalRunner::from_config(&setup.eval_config);
        let verdict = runner.run(&outcome.trace);
        eval_verdict = Some(verdict.clone());
        eprintln!(
            "[oah] eval: {}/{} resolved{} — {}",
            verdict.resolved,
            verdict.total,
            verdict
                .dollars_per_resolved
                .map(|d| format!(" (${d:.2} per resolved)"))
                .unwrap_or_default(),
            if verdict.passed { "PASS" } else { "FAIL" }
        );
        if !verdict.passed {
            eval_failed = true;
        }
        outcome.trace.spans.push(eval_span(&verdict));
        // Lifecycle event: eval_finished. The eval span above is
        // the grade; this event span (with any hook output) sits
        // next to it in the trace. The eval never grades either
        // span: both are appended after grading.
        let mut eval_payload = json!({
            "passed": verdict.passed,
            "resolved": verdict.resolved,
            "total": verdict.total,
            "dollars_per_resolved": verdict.dollars_per_resolved,
        });
        // Same model context every loop event carries, from the
        // trace's own record of what ran.
        open_agent_harness::hooks::enrich_with_model_context(
            &mut eval_payload,
            outcome.trace.meta["provider"].as_str().unwrap_or(""),
            &outcome.trace.model.clone(),
        );
        let eval_event = setup.hooks.fire("eval_finished", &eval_payload);
        for w in &eval_event.warnings {
            eprintln!("[oah] warning: {w}");
        }
        // A repeat of an advisory already shown in the run is
        // counted, not re-printed; surface counts that arrived
        // after the run's own summary instead of dropping them.
        for w in setup.hooks.take_repeated_warning_summaries() {
            eprintln!("[oah] warning: {w}");
        }
        let mut event_span = Span::new("other", "eval_finished");
        event_span.inputs = eval_payload;
        if !eval_event.outputs.is_empty() {
            event_span.outputs = json!(eval_event
                .outputs
                .iter()
                .map(|o| o.to_json())
                .collect::<Vec<_>>());
        }
        outcome.trace.spans.push(event_span);
        std::fs::write(&tp, outcome.trace.to_json())?;
    }
    // Lessons: capture candidates / promotions from this run's
    // trace (and its eval verdict, when graded). Best-effort.
    capture_lessons(&outcome.trace, eval_verdict.as_ref());
    capture_outcome(&outcome.trace, eval_verdict.as_ref());
    capture_artifact(&outcome.trace, None, Vec::new());
    Ok(if eval_failed {
        // A run that fails its eval is reported as failed, not completed.
        2
    } else {
        match outcome.stop {
            open_agent_harness::agent::AgentStop::Completed => 0,
            _ => 2,
        }
    })
}

/// Agent teams: wait for a run's team to go idle, then roll the
/// members' traces and spend into the run's outcome (shared by
/// `oah run` and each `oah loop` cycle — a cycle is a normal run,
/// and its team behaves exactly as a normal run's does).
async fn rollup_team_outcome(
    team: &Arc<open_agent_harness::team::Team>,
    outcome: &mut open_agent_harness::agent::RunOutcome,
) {
    team.wait_all_idle().await;
    if let Some(span) = team.collect_span() {
        outcome.trace.spans.push(span);
    }
    let entries = team.collect_entries();
    if !entries.is_empty() {
        for e in entries {
            outcome.spend_ledger.record(e);
        }
        let (u, c) = outcome.spend_ledger.totals();
        outcome.usage = u;
        outcome.cost_usd = c;
        if c.is_none() {
            outcome.trace.meta["cost_unknown"] = json!(true);
        }
    }
    outcome.trace.meta["team"] = team.meta_json();
}

// ---------------- loop ----------------

/// Arguments for `oah loop`.
#[derive(clap::Args)]
struct LoopArgs {
    /// The task each cycle works on. Optional with `--watch-pr`,
    /// which supplies a default CI-fix task.
    task: Option<String>,
    /// Check command run after each cycle (`bash -c` in the
    /// working directory); exit 0 = the goal is met, and the loop
    /// stops with success.
    #[arg(long)]
    check: Option<String>,
    /// PR/CI recipe: watch a pull request's checks instead of a
    /// `--check` command. `--watch-pr` alone watches the current
    /// branch's PR; `--watch-pr 12` watches PR 12. The check is
    /// `gh pr checks <n>`; the loop never pushes (human-only).
    #[arg(long, num_args = 0..=1, default_missing_value = "0")]
    watch_pr: Option<u64>,
    /// Maximum cycles before the loop stops (default: `[loop]
    /// max_cycles` in oah.toml, else 10).
    #[arg(long)]
    max_cycles: Option<usize>,
    /// Seconds to wait between cycles (default 0).
    #[arg(long, default_value_t = 0)]
    interval_secs: u64,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    max_steps: Option<usize>,
    /// Total token budget across ALL cycles (not per cycle).
    #[arg(long)]
    budget_tokens: Option<u64>,
    /// Total cost budget across ALL cycles (not per cycle).
    #[arg(long)]
    budget_cost: Option<f64>,
    /// Session file (default: a new `loop-<ts>.jsonl` in the
    /// sessions directory; every cycle appends its own segment).
    #[arg(long)]
    session: Option<PathBuf>,
    /// Trace file base: cycle N writes `<base>-cycle-<N>.json`.
    #[arg(long)]
    trace_out: Option<PathBuf>,
    /// Working directory for tools and the check.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Script file for the fake provider (--provider fake).
    #[arg(long)]
    script: Option<PathBuf>,
    /// Standing approval: approve every human-only action
    /// without asking (dangerous; off by default). Without it,
    /// approval is one attempt at a time — each human-only call
    /// asks with its exact scope, and a retry asks again.
    /// Standing approval never covers a read/grep outside the
    /// working directory, or a deletion whose target is not
    /// literally visible (glob, variable, substitution,
    /// search/stdin-selected): those always need a fresh
    /// approval (asked interactively, denied
    /// non-interactively).
    #[arg(long)]
    approve_all: bool,
    /// Ask before human-only actions (default in a loop is deny).
    #[arg(long)]
    ask: bool,
    /// Allow builder and critic to share a model family.
    #[arg(long)]
    single_model: bool,
}

/// Arguments for `oah auto` (autonomous mode).
#[derive(clap::Args)]
struct AutoArgs {
    /// The task to complete autonomously. Omit with `--resume`
    /// (the task comes from the saved run state).
    task: Option<String>,
    /// Completion check command (`bash -c` in the working
    /// directory; exit 0 = the task is verified complete). When
    /// given — or when `[[checks]]` are configured — checks are
    /// the completion evidence; otherwise a fresh-context
    /// verifier agent judges the work against the task.
    #[arg(long)]
    check: Option<String>,
    /// Maximum plan/build/verify rounds (default: `[auto]
    /// max_rounds`, else 8).
    #[arg(long)]
    max_rounds: Option<usize>,
    /// Maximum failed attempts per track before the track
    /// escalates to the human (default: `[auto]
    /// max_track_attempts`, else 3).
    #[arg(long)]
    max_attempts: Option<usize>,
    /// Wall-clock cap in seconds for this invocation (default:
    /// `[auto] max_wall_secs`, else 3600). Checked at wave/round
    /// boundaries — a wave in flight is not interrupted.
    #[arg(long)]
    max_wall_secs: Option<u64>,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    max_steps: Option<usize>,
    /// Total token budget across the WHOLE run — planner,
    /// workers, and verifiers (default: the run's configured
    /// token budget).
    #[arg(long)]
    budget_tokens: Option<u64>,
    /// Total cost budget across the WHOLE run (default: the
    /// run's configured cost budget).
    #[arg(long)]
    budget_cost: Option<f64>,
    /// Session file (default: a new `auto-<ts>.jsonl` in the
    /// sessions directory). The run state lives beside it as
    /// `<session>.auto.json`.
    #[arg(long)]
    session: Option<PathBuf>,
    /// Resume a paused autonomous run from its session file (or
    /// a session number, like `oah sessions`): answers the
    /// pending human ask, if any, and keeps driving.
    #[arg(long)]
    resume: Option<PathBuf>,
    /// Where to write the OpenAgentEval-format trace (default:
    /// traces dir).
    #[arg(long)]
    trace_out: Option<PathBuf>,
    /// Working directory for tools and checks.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Script file for the fake provider (--provider fake).
    #[arg(long)]
    script: Option<PathBuf>,
    /// Allow builder and verifier to share a model family
    /// (verifier is then advisory-only).
    #[arg(long)]
    single_model: bool,
    /// Standing approval: approve every human-only action
    /// without asking (dangerous; off by default). Without it,
    /// approval is one attempt at a time — each human-only call
    /// asks with its exact scope, and a retry asks again.
    /// Standing approval never covers a read/grep outside the
    /// working directory, or a deletion whose target is not
    /// literally visible (glob, variable, substitution,
    /// search/stdin-selected): those always need a fresh
    /// approval (asked interactively, denied
    /// non-interactively).
    #[arg(long)]
    approve_all: bool,
    /// Do not attach the tool-output index for this run (auto
    /// mode attaches it by default; `[context] tool_index =
    /// false` in oah.toml does the same).
    #[arg(long)]
    no_tool_index: bool,
}

/// A copy of `setup` whose agent budgets are the given ones —
/// the loop rebuilds each cycle's agent with the *remaining*
/// loop budget, so the per-run gate enforces the loop total.
fn setup_with_budgets(setup: &Setup, token_budget: Option<u64>, cost_budget: Option<f64>) -> Setup {
    let mut agent_config = setup.agent_config.clone();
    if token_budget.is_some() {
        agent_config.token_budget = token_budget;
    }
    if cost_budget.is_some() {
        agent_config.cost_budget_usd = cost_budget;
    }
    Setup {
        provider: setup.provider.clone(),
        provider_id: setup.provider_id.clone(),
        model: setup.model.clone(),
        registry: setup.registry.clone(),
        agent_config,
        critic: setup.critic.clone(),
        fallback: setup.fallback.clone(),
        router: setup.router.clone(),
        hooks: setup.hooks.clone(),
        eval_config: setup.eval_config.clone(),
        team: setup.team.clone(),
        sandbox: setup.sandbox.clone(),
        checkpoints_enabled: setup.checkpoints_enabled,
        scratchpad_enabled: setup.scratchpad_enabled,
        tool_index_enabled: setup.tool_index_enabled,
        tool_index_path: setup.tool_index_path.clone(),
    }
}

/// The trace path for one loop cycle: `<base>-cycle-<n>.json`
/// when `--trace-out` names a base, else the traces dir.
fn loop_trace_path(args: &LoopArgs, loop_id: &str, cycle: usize) -> Result<PathBuf> {
    if let Some(p) = &args.trace_out {
        let stem = p
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "trace".to_string());
        let parent = p
            .parent()
            .map(|x| x.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        return Ok(parent.join(format!("{stem}-cycle-{cycle}.json")));
    }
    let dir = open_agent_harness::paths::data_dir()
        .ok_or_else(|| anyhow!("no data directory"))?
        .join("oah")
        .join("traces");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("trace-{loop_id}-cycle-{cycle}.json")))
}

/// Resolve the current branch's PR number via `gh pr view`
/// (the `--watch-pr` pre-flight). Any failure — `gh` erroring,
/// no PR, unparseable output — is an honest stop message, not a
/// loop that retries a check which can never pass.
fn resolve_pr_number(cwd: &std::path::Path) -> Result<u64, String> {
    let out = std::process::Command::new("gh")
        .args(["pr", "view", "--json", "number"])
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("could not run `gh pr view`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stderr = stderr.trim();
        return Err(format!(
            "no PR found for the current branch{}",
            if stderr.is_empty() {
                String::new()
            } else {
                format!(" (gh said: {stderr})")
            }
        ));
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("could not parse `gh pr view` output: {e}"))?;
    v.get("number")
        .and_then(|n| n.as_u64())
        .ok_or_else(|| "could not parse `gh pr view` output: no numeric \"number\" field".to_string())
}

/// `oah loop "<task>" --check "<command>"`: run-check-act
/// cycles — one agent run per cycle, the check after each, the
/// failing output fed into the next cycle's prompt — until the
/// check passes or a stop condition hits (see `looping.rs` for
/// the taxonomy). `--watch-pr` is the PR/CI recipe over the same
/// driver. Exit 0 only when the check passed.
async fn cmd_loop(args: LoopArgs) -> Result<i32> {
    use open_agent_harness::looping::{
        render_summary, run_check, CycleRecord, LoopBudget, LoopStop,
    };
    if args.check.is_some() && args.watch_pr.is_some() {
        return Err(anyhow!(
            "--check and --watch-pr are alternatives; pass one"
        ));
    }
    let cwd = args
        .cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    // Resolve the task + check for the chosen mode. The watch-pr
    // pre-flight runs before any setup: a missing `gh` or a
    // missing PR stops the loop honestly, before cycle 1.
    let (task, check_cmd, check_desc) = if let Some(want) = args.watch_pr {
        if open_agent_harness::looping::find_on_path("gh").is_none() {
            eprintln!(
                "[oah] loop stopped before cycle 1: the --watch-pr recipe needs the `gh` CLI, but no `gh` was found on PATH. Install GitHub CLI, or use --check with your own command."
            );
            return Ok(2);
        }
        let number = if want > 0 {
            want
        } else {
            match resolve_pr_number(&cwd) {
                Ok(n) => n,
                Err(why) => {
                    eprintln!("[oah] loop stopped before cycle 1: {why}");
                    return Ok(2);
                }
            }
        };
        let task = args.task.clone().unwrap_or_else(|| {
            "The PR's CI is failing. Read the failing checks, fix the code locally, and re-run the relevant tests."
                .to_string()
        });
        (
            task,
            format!("gh pr checks {number}"),
            format!("gh pr checks {number} (PR #{number})"),
        )
    } else {
        let Some(check) = args.check.clone() else {
            return Err(anyhow!(
                "`oah loop` needs a check: --check \"<shell command>\" (or --watch-pr for the PR/CI recipe)"
            ));
        };
        let Some(task) = args.task.clone() else {
            return Err(anyhow!(
                "`oah loop` needs a task: oah loop \"your task\" --check \"<command>\""
            ));
        };
        (task, check.clone(), check)
    };

    // Preflight (the diagnosing-bugs discipline): the check must
    // be RED before cycle 1 — a check that already passes means
    // the bug is absent or the check cannot catch it, and a check
    // that cannot run would spin the loop on noise. Both refuse,
    // before any model spend.
    let preflight_tail = match open_agent_harness::looping::preflight_check(&check_cmd, &cwd) {
        open_agent_harness::looping::Preflight::Ready(outcome) => {
            eprintln!(
                "[oah] loop preflight: check is red (exit {:?}) — starting",
                outcome.exit_code
            );
            outcome.output_tail.clone()
        }
        open_agent_harness::looping::Preflight::RefusePassed(_) => {
            eprintln!(
                "[oah] loop stopped before cycle 1: the check already passes — the bug is absent, or this check cannot catch it. Loop refused (a green check has nothing to fix)."
            );
            return Ok(2);
        }
        open_agent_harness::looping::Preflight::RefuseNotRun(why) => {
            eprintln!(
                "[oah] loop stopped before cycle 1: the check could not run: {why}. Loop refused (a check that cannot run proves nothing)."
            );
            return Ok(2);
        }
    };

    let cfg = open_agent_harness::config::load()?;
    let max_cycles = match args.max_cycles {
        Some(0) => {
            return Err(anyhow!("--max-cycles must be at least 1"));
        }
        Some(n) => n,
        None => cfg.loop_max_cycles()?.unwrap_or(10),
    };

    // Budgets are loop-level: the flags (or the run's configured
    // budgets) set ONE total across all cycles; each cycle's
    // agent is built with what remains.
    let run_args = RunArgs {
        task: Some(task.clone()),
        provider: args.provider.clone(),
        model: args.model.clone(),
        base_url: None,
        spec: None,
        require_spec: false,
        max_steps: args.max_steps,
        budget_tokens: None,
        budget_cost: None,
        session: None,
        resume: None,
        trace_out: None,
        eval: false,
        stream: false,
        approve_all: args.approve_all,
        ask: args.ask,
        cwd: args.cwd.clone(),
        script: args.script.clone(),
        single_model: args.single_model,
        sandbox: None,
        scope: Vec::new(),
        plan: false,
        no_checkpoints: false,
        no_code_index: false,
        until_done: false,
        lean: false,
                standard: false,
        bash_only: false,
        scratchpad: false,
        tool_index: false,
        self_manage: false,
    };
    let setup = setup(&run_args, false).await?;
    let mut budget = LoopBudget::new(
        args.budget_tokens.or(setup.agent_config.token_budget),
        args.budget_cost.or(setup.agent_config.cost_budget_usd),
    );

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let loop_id = format!("loop-{ts}");
    let session_path = match &args.session {
        Some(p) => p.clone(),
        None => session::sessions_dir()?.join(format!("{loop_id}.jsonl")),
    };
    let mut writer = SessionWriter::create(&session_path)?;
    // Agent teams: one team for the whole loop (it belongs to the
    // loop's session), attached to every cycle's agent — a cycle
    // is a normal run, so its team behaves as a normal run's does.
    let team: Option<Arc<open_agent_harness::team::Team>> = match &setup.team {
        Some(settings) => {
            let dir = open_agent_harness::team::team_dir_for_session(&session_path);
            let session_id = session_path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "session".to_string());
            let graph_dir = open_agent_harness::graph::default_dir().ok();
            let t = open_agent_harness::team::Team::create(
                session_id,
                dir,
                settings.clone(),
                0,
                graph_dir,
                cwd.clone(),
            )?;
            eprintln!("[oah] teams: team dir {}", t.dir.display());
            Some(t)
        }
        None => None,
    };
    if ui::err().rich {
        let lu = ui::err();
        eprintln!(
            "{}",
            lu.rule(Some(&format!("loop {loop_id} · check: {check_desc}")))
        );
        eprintln!(
            "{} {} {}",
            lu.paint(ui::Role::Faint, "task:"),
            task,
            lu.paint(
                ui::Role::Faint,
                &format!(
                    "| max cycles: {max_cycles} | session: {}",
                    session_path.display()
                )
            )
        );
    } else {
        eprintln!(
            "[oah] loop {loop_id}: task: {task} | check: {check_desc} | max cycles: {max_cycles} | session: {}",
            session_path.display()
        );
    }

    let mut cycles: Vec<CycleRecord> = Vec::new();
    // Cycle 1 sees the preflight's red output in the same format
    // later cycles get from their post-cycle check — the agent
    // never works blind on a failure the harness already saw.
    let mut next_prompt = format!(
        "{task}\n\n[loop cycle 1 of {max_cycles}] The check `{check_desc}` failed with:\n{}\nFix it.",
        preflight_tail.trim_end()
    );
    let stop: LoopStop;
    let mut cycle = 0usize;
    loop {
        cycle += 1;
        // A cycle that would start already over the loop budget
        // never runs.
        if let Some(why) = budget.exhausted() {
            stop = LoopStop::Budget(why);
            break;
        }
        if ui::err().rich {
            eprintln!(
                "\n{}",
                ui::err().rule(Some(&format!("cycle {cycle} of {max_cycles}")))
            );
        }
        let cycle_setup =
            setup_with_budgets(&setup, budget.remaining_tokens(), budget.remaining_cost());
        let mut agent = make_agent(&cycle_setup, &run_args);
        agent.team = team.clone();
        let task_id = format!("{loop_id}/cycle-{cycle}");
        let mut events = PrintEvents::new();
        let result = agent
            .run(
                &task_id,
                vec![Message::user_text(next_prompt.clone())],
                Some(&mut writer),
                &mut events,
            )
            .await;
        let mut outcome = match result {
            Ok(o) => o,
            Err(e) => {
                stop = LoopStop::CycleError(format!("{e}"));
                break;
            }
        };
        if let Some(team) = &team {
            rollup_team_outcome(team, &mut outcome).await;
        }
        budget.record(&outcome.usage, outcome.cost_usd);
        let mut record = CycleRecord {
            cycle,
            run_stop: outcome.stop.as_str().to_string(),
            steps: outcome.steps,
            tokens: outcome.usage.total(),
            cost_usd: outcome.cost_usd,
            check_passed: None,
            human_only_blocks: outcome.human_only_blocks.clone(),
            waiting_human: outcome
                .human_wait
                .as_ref()
                .map(|b| b.instructions.clone()),
        };
        print_outcome(&outcome, events.streamed, cycle_setup.agent_config.cost_budget_usd, None);
        outcome.trace.meta["loop_id"] = json!(loop_id);
        outcome.trace.meta["loop_cycle"] = json!(cycle);
        outcome.trace.meta["loop_check"] = json!(check_desc);
        // A cycle paused on a human action ends the loop: the
        // check has nothing to judge (the work is not done, it
        // is waiting), and no later cycle can pass the same
        // wall. The cycle's records are written like any
        // terminal cycle's, and the session keeps the pending
        // wait for the resume.
        if let Some(block) = outcome.human_wait.clone() {
            let tp = loop_trace_path(&args, &loop_id, cycle)?;
            std::fs::write(&tp, outcome.trace.to_json())?;
            eprintln!("[oah] loop cycle {cycle} trace: {}", tp.display());
            record_run_in_graph_and_memory(&outcome.trace, &session_path);
            capture_lessons(&outcome.trace, None);
            capture_outcome(&outcome.trace, None);
            capture_artifact(&outcome.trace, None, Vec::new());
            cycles.push(record);
            stop = LoopStop::WaitingHuman(block);
            break;
        }
        // Run the check (harness-executed, in the working
        // directory — for --watch-pr it is `gh pr checks <n>`,
        // which is read-only).
        let check = match run_check(&check_cmd, &cwd) {
            Ok(c) => c,
            Err(why) => {
                // The check never ran: write the cycle's trace,
                // then stop honestly — a check that cannot run is
                // neither a pass nor a fail.
                let tp = loop_trace_path(&args, &loop_id, cycle)?;
                std::fs::write(&tp, outcome.trace.to_json())?;
                cycles.push(record);
                stop = LoopStop::CheckSpawnError(why);
                break;
            }
        };
        record.check_passed = Some(check.passed);
        outcome.trace.meta["loop_check_passed"] = json!(check.passed);
        let tp = loop_trace_path(&args, &loop_id, cycle)?;
        std::fs::write(&tp, outcome.trace.to_json())?;
        eprintln!("[oah] loop cycle {cycle} trace: {}", tp.display());
        record_run_in_graph_and_memory(&outcome.trace, &session_path);
        capture_lessons(&outcome.trace, None);
        capture_outcome(&outcome.trace, None);
        // Only the completing cycle is a finished run worth a
        // bundle; failed cycles are attempts, not artifacts.
        if check.passed {
            capture_artifact(&outcome.trace, None, Vec::new());
        }
        let human_blocks = outcome.human_only_blocks.clone();
        cycles.push(record);
        if check.passed {
            stop = LoopStop::CheckPassed;
            break;
        }
        // The gate rule: a cycle that was denied a human-only
        // action, with the check still failing, ends the loop.
        // More cycles cannot get past a human's gate, and the
        // loop never retries around it.
        if !human_blocks.is_empty() {
            stop = LoopStop::HumanOnly(human_blocks);
            break;
        }
        if let Some(why) = budget.exhausted() {
            stop = LoopStop::Budget(why);
            break;
        }
        if cycle >= max_cycles {
            stop = LoopStop::MaxCycles;
            break;
        }
        if args.interval_secs > 0 {
            eprintln!(
                "[oah] loop: waiting {}s before cycle {}",
                args.interval_secs,
                cycle + 1
            );
            tokio::time::sleep(std::time::Duration::from_secs(args.interval_secs)).await;
        }
        next_prompt = format!(
            "{task}\n\n[loop cycle {} of {max_cycles}] The check `{check_desc}` failed with:\n{}\nFix it.",
            cycle + 1,
            check.output_tail.trim_end()
        );
    }
    // Gate handoff wizard: a human-only stop whose remainder is
    // a procedure gets a staged wizard (fixed template; the run
    // fills only the stages + the resume command).
    if let LoopStop::HumanOnly(blocks) = &stop {
        let name = format!("oah-wizard-{loop_id}.sh");
        match open_agent_harness::wizard::emit_handoff_wizard(
            blocks,
            &open_agent_harness::wizard::resume_command(),
            &cwd,
            &name,
        ) {
            Ok(path) => eprintln!(
                "[oah] handoff wizard: {} — walk it to do the human stages, then resume",
                path.display()
            ),
            Err(e) => eprintln!("[oah] warning: could not emit handoff wizard: {e}"),
        }
    }
    eprintln!(
        "{}",
        render_summary(&loop_id, &check_desc, &cycles, &budget, &stop)
    );
    Ok(if stop.success() { 0 } else { 2 })
}

// ---------------- auto (autonomous mode) ----------------

use open_agent_harness::autonomous::{
    classify_harness_issue, AutoAsk, AutoCaps, AutoState, AutoStatus, HarnessIssueKind, NextStep,
    TrackStatus, VerifyRecord,
};

/// Build the `RunArgs` the shared `setup()` needs from auto flags.
fn auto_run_args(args: &AutoArgs) -> RunArgs {
    RunArgs {
        task: args.task.clone(),
        provider: args.provider.clone(),
        model: args.model.clone(),
        base_url: None,
        spec: None,
        require_spec: false,
        max_steps: args.max_steps,
        budget_tokens: args.budget_tokens,
        budget_cost: args.budget_cost,
        session: None,
        resume: None,
        trace_out: args.trace_out.clone(),
        eval: false,
        stream: false,
        approve_all: args.approve_all,
        ask: false,
        cwd: args.cwd.clone(),
        script: args.script.clone(),
        single_model: args.single_model,
        sandbox: None,
        scope: Vec::new(),
        plan: false,
        no_checkpoints: false,
        no_code_index: false,
        until_done: false,
        lean: false,
                standard: false,
        bash_only: false,
        scratchpad: false,
        tool_index: false,
        self_manage: false,
    }
}

/// Recover a worker's human block from its trace meta (the agent
/// loop records `human_wait` there when a run pauses — see
/// humanwait.rs). The trace rendering omits the verbatim tool
/// input; for a bash block the command text *is* the input, so
/// the block is reconstructed with it.
fn auto_block_from_trace(trace: &Trace) -> Option<HumanBlock> {
    let hw = trace.meta.get("human_wait")?;
    let get = |k: &str| hw.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let command = get("command");
    if command.is_empty() {
        return None;
    }
    Some(HumanBlock {
        tool: {
            let t = get("tool");
            if t.is_empty() {
                "bash".to_string()
            } else {
                t
            }
        },
        input: json!({ "command": command }),
        command,
        instructions: get("instructions"),
        reason: get("reason"),
        detail: get("detail"),
    })
}

/// The worker prompt for one track attempt. A retry carries the
/// previous attempt's stop and output, and demands a different
/// approach — repeating the failed path is how runs spin.
fn auto_worker_prompt(
    state: &AutoState,
    track: &open_agent_harness::orchestrator::Track,
    caps: &AutoCaps,
) -> String {
    let owned = if track.owned_files.is_empty() {
        "(none declared)".to_string()
    } else {
        track.owned_files.join(", ")
    };
    let mut prompt = format!(
        "You are a worker agent implementing one track of a larger task. An autonomous harness is driving the whole task: it will keep spawning workers until the task is verified complete, so finish your track fully and report honestly — do not declare the overall task done, that judgement belongs to the verifier.\n\nOVERALL TASK:\n{}\n\nYOUR TRACK: {}\n{}\nOwned files: {}\nDone criteria: {}\n\nImplement only your track. When finished, summarize what you did and how the done criteria are met.",
        state.task, track.name, track.task, owned, track.done_criteria
    );
    if let Some(digest) = &state.planner_digest {
        prompt.push_str(&format!(
            "\n\nPLANNER FINDINGS (already explored — trust this and search_outputs before re-reading files; re-exploring what the planner read is wasted budget):\n{digest}"
        ));
    }
    prompt.push_str(&format!("\n\n{}", caps.model_note()));
    if let Some(ts) = state.track(&track.name) {
        if ts.attempts > 0 {
            prompt.push_str(&format!(
                "\n\nRETRY — attempt {}: your previous attempt at this track stopped ({}) without completing it. Take a DIFFERENT approach this time; do not repeat the failed path. The previous attempt's output was:\n{}",
                ts.attempts + 1,
                ts.last_stop.as_deref().unwrap_or("unknown stop"),
                ts.last_output
            ));
        }
    }
    prompt
}

/// One verification pass over the finished work. Evidence, in
/// the order the sources are configured: a `--check` command,
/// the configured `[[checks]]`, or — with neither — a
/// fresh-context verifier agent. Every configured source must
/// pass; the gaps text feeds the replan.
struct AutoVerification {
    passed: bool,
    source: String,
    summary: String,
    gaps: String,
    spans: Vec<Span>,
    usage: Usage,
    cost_usd: Option<f64>,
}

#[allow(clippy::too_many_arguments)]
async fn auto_verify(
    setup: &Setup,
    run_args: &RunArgs,
    verifier_provider: Arc<dyn Provider>,
    verifier_model: &str,
    single_model: bool,
    state: &AutoState,
    check_cmd: &Option<String>,
    cfg_checks: &[open_agent_harness::verify::CheckDef],
    cwd: &Path,
    events: &mut PrintEvents,
) -> Result<AutoVerification> {
    let mut sources: Vec<String> = Vec::new();
    let mut summaries: Vec<String> = Vec::new();
    let mut gaps: Vec<String> = Vec::new();
    let mut spans: Vec<Span> = Vec::new();
    let mut usage = Usage::default();
    let mut cost: Option<f64> = Some(0.0);
    let mut passed = true;

    if let Some(cmd) = check_cmd {
        sources.push(format!("check: {cmd}"));
        match open_agent_harness::looping::run_check(cmd, cwd) {
            Ok(outcome) => {
                let mut span = Span::new("other", "auto/check");
                span.outputs = json!(outcome.output_tail);
                span.error = if outcome.passed {
                    None
                } else {
                    Some(format!("check exited {:?}", outcome.exit_code))
                };
                spans.push(span);
                if outcome.passed {
                    summaries.push("check passed".to_string());
                } else {
                    passed = false;
                    summaries.push(format!("check failed (exit {:?})", outcome.exit_code));
                    gaps.push(format!(
                        "The check `{cmd}` failed (exit {:?}) with:\n{}",
                        outcome.exit_code, outcome.output_tail
                    ));
                }
            }
            Err(why) => {
                passed = false;
                summaries.push(format!("check could not run: {why}"));
                gaps.push(format!(
                    "The check `{cmd}` could not run at all: {why}. Fix the check setup so it can run."
                ));
            }
        }
    }
    if !cfg_checks.is_empty() {
        sources.push("checks ([[checks]])".to_string());
        let report = open_agent_harness::verify::verify(cfg_checks, cwd)?;
        for r in &report.results {
            let mut span = Span::new("other", "auto/verify-check");
            span.inputs = json!({ "check": r.name, "checked": r.checked });
            span.outputs = json!(r.reason);
            span.error = if r.passed {
                None
            } else {
                Some(r.reason.clone())
            };
            spans.push(span);
        }
        if report.passed {
            summaries.push("all [[checks]] passed".to_string());
        } else {
            passed = false;
            let failed: Vec<String> = report
                .results
                .iter()
                .filter(|r| !r.passed)
                .map(|r| format!("{} — {}\n{}", r.name, r.reason, r.output_tail))
                .collect();
            summaries.push(format!("{} check(s) failed", failed.len()));
            gaps.push(format!(
                "These configured checks failed:\n{}",
                failed.join("\n")
            ));
        }
    }
    if sources.is_empty() {
        sources.push("verifier".to_string());
        let sections = state
            .tracks
            .iter()
            .map(|ts| {
                let track_task = state
                    .plan
                    .as_ref()
                    .and_then(|p| p.tracks.iter().find(|t| t.name == ts.name))
                    .map(|t| format!("{}\nDone criteria: {}", t.task, t.done_criteria))
                    .unwrap_or_default();
                format!(
                    "### Track {} ({})\n{}\n\nWorker output:\n{}",
                    ts.name,
                    ts.last_stop.as_deref().unwrap_or(""),
                    track_task,
                    ts.last_output
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let verifier = phase_agent(
            setup,
            run_args,
            phase_registry(setup, Phase::Review),
            Phase::Review,
            "You are the Verifier for an autonomous run — a fresh reviewer who did none of this work. Judge only whether the original task is fully satisfied by the track results, reading files with your read-only tools when the outputs are not proof enough. End with exactly one line: 'VERDICT: PASS' or 'VERDICT: BLOCK'. After a BLOCK, add a line 'GAPS:' followed by one concrete, actionable gap per line.".to_string(),
            single_model,
            false,
            verifier_provider,
            verifier_model.to_string(),
        );
        let out = verifier
            .run(
                "auto/verify",
                vec![Message::user_text(format!(
                    "Verify this autonomously executed task.\n\nTASK:\n{}\n\nTRACK RESULTS:\n{}",
                    state.task, sections
                ))],
                None,
                events,
            )
            .await?;
        usage.add(&out.usage);
        cost = match (cost, out.cost_usd) {
            (Some(acc), Some(c)) => Some(acc + c),
            _ => None,
        };
        let mut span = Span::new("agent", "auto/verifier");
        span.tokens_in = out.trace.spans.iter().map(|s| s.tokens_in).sum();
        span.tokens_out = out.trace.spans.iter().map(|s| s.tokens_out).sum();
        span.children = out.trace.spans.clone();
        span.meta = json!({ "stop": out.stop.as_str() });
        spans.push(span);
        match verdict_of(&out) {
            Some(true) => summaries.push("verifier: VERDICT: PASS".to_string()),
            Some(false) => {
                passed = false;
                summaries.push("verifier: VERDICT: BLOCK".to_string());
                let gap_text = out
                    .final_text
                    .split_once("GAPS:")
                    .map(|(_, rest)| rest.trim().to_string())
                    .unwrap_or_else(|| out.final_text.clone());
                gaps.push(format!(
                    "The verifier blocked completion with these gaps:\n{gap_text}"
                ));
            }
            None => {
                // No verdict is never a pass.
                passed = false;
                summaries.push(format!(
                    "verifier returned no verdict (stop: {})",
                    out.stop.as_str()
                ));
                gaps.push(format!(
                    "The verifier produced no usable verdict. Its output was:\n{}",
                    out.final_text
                ));
            }
        }
    }

    // Cost: check sources call no model, so `cost` only moves in
    // the verifier branch (Some(0.0) when only checks ran).
    Ok(AutoVerification {
        passed,
        source: sources.join(" + "),
        summary: summaries.join("; "),
        gaps: gaps.join("\n\n"),
        spans,
        usage,
        cost_usd: cost,
    })
}

/// Ask the human about a non-step ask at a resume (human-only
/// track, gate denial, exhausted track). Prints the panel and
/// reads one answer line: Enter/`done`, `skip`, `abort`; EOF is
/// an abort, never a faked "done" — the `resolve_pending_wait`
/// rule.
fn auto_ask_panel(ask: &AutoAsk) -> WaitDecision {
    let u = ui::err();
    let (title, body_lines, done_means, skip_means): (&str, Vec<String>, &str, &str) = match ask {
        AutoAsk::HumanOnlyTrack { track, task } => (
            "waiting on you",
            vec![
                format!("Track '{track}' is a human-only procedure — no worker can do it:"),
                format!("  {task}"),
                String::new(),
                "Do it yourself, in your own way, then answer.".to_string(),
            ],
            "mark the track complete (you did it)",
            "drop the track — its dependents are stranded and the run ends incomplete",
        ),
        AutoAsk::GateDenied { track, subjects } => (
            "waiting on you",
            vec![
                format!("Track '{track}' was denied human-only action(s):"),
                format!("  {}", subjects.join("; ")),
                String::new(),
                "The harness will not route around the gate. Do the action yourself if it should happen.".to_string(),
            ],
            "retry the track (attempts reset)",
            "drop the track — its dependents are stranded and the run ends incomplete",
        ),
        AutoAsk::DecisionNeeded {
            track,
            failure,
            attempts,
        } => (
            "waiting on you",
            vec![
                format!("Track '{track}' failed {attempts} attempt(s) and cannot move forward on its own."),
                format!("Last stop: {failure}"),
                String::new(),
                "Give it another chance (perhaps after fixing something out-of-band), or drop it.".to_string(),
            ],
            "retry the track (attempts reset)",
            "drop the track — its dependents are stranded and the run ends incomplete",
        ),
        AutoAsk::StepBlock { .. } => unreachable!("step blocks resolve via resolve_pending_wait"),
    };
    let mut lines = body_lines;
    lines.push(String::new());
    lines.push(format!("Enter / done — {done_means}"));
    lines.push(format!("skip — {skip_means}"));
    lines.push("abort — end the run here (task NOT complete)".to_string());
    if u.rich {
        let body: Vec<String> = lines
            .iter()
            .flat_map(|l| {
                if l.is_empty() {
                    vec![String::new()]
                } else {
                    ui::wrap(l, u.width.saturating_sub(6))
                }
            })
            .collect();
        eprintln!("\n{}", u.panel(title, &body, ui::Role::Warn));
    } else {
        eprintln!("\n[oah] WAITING ON YOU");
        for l in &lines {
            eprintln!("[oah] {l}");
        }
    }
    eprint!("[oah] your answer (Enter/done, skip, abort): ");
    let _ = std::io::stderr().flush();
    let stdin = std::io::stdin();
    let mut line = String::new();
    {
        use std::io::BufRead as _;
        let mut lock = stdin.lock();
        match lock.read_line(&mut line) {
            Ok(0) | Err(_) => return WaitDecision::Abort,
            Ok(_) => {}
        }
    }
    match line.trim().to_ascii_lowercase().as_str() {
        "" | "done" | "y" | "yes" => WaitDecision::Done,
        "skip" => WaitDecision::Skip,
        _ => WaitDecision::Abort,
    }
}

/// `oah auto "<task>"`: the completion-driven driver (see
/// docs/AUTONOMOUS.md). Plans the task as a track graph, runs the
/// ready frontier as parallel delegated workers, retries failed
/// tracks with changed approaches, replans from verification
/// gaps, and verifies completion against evidence. Stops only on
/// verified completion, a genuine human block (`waiting_human`,
/// resumable), or a configured cap (honest NOT-complete). Exit 0
/// only when verification passed.
async fn cmd_auto(args: AutoArgs) -> Result<i32> {
    use open_agent_harness::looping::LoopBudget;

    let invocation_started = std::time::Instant::now();
    let resuming = args.resume.is_some();

    // Session + state paths. A resume names the session (path or
    // `oah sessions` number); a fresh run refuses to mix into an
    // existing session/state.
    let session_path = if let Some(resume) = &args.resume {
        session::resolve_resume_arg(resume)?
    } else if let Some(p) = &args.session {
        p.clone()
    } else {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        session::sessions_dir()?.join(format!("auto-{ts}.jsonl"))
    };
    let state_path = AutoState::state_path_for(&session_path);

    let mut state: AutoState = if resuming {
        if !state_path.exists() {
            return Err(anyhow!(
                "no autonomous run state beside {} — was that session an `oah auto` run?",
                session_path.display()
            ));
        }
        AutoState::load(&state_path)?
    } else {
        let Some(task) = args.task.clone() else {
            return Err(anyhow!(
                "`oah auto` needs a task: oah auto \"your task\" (or --resume <session>)"
            ));
        };
        if state_path.exists() || session_path.exists() {
            return Err(anyhow!(
                "session {} already exists — resume it with `oah auto --resume {}`, or pick a new --session",
                session_path.display(),
                session_path.display()
            ));
        }
        AutoState::new(&task)
    };
    if state.status == AutoStatus::Complete {
        println!(
            "{}",
            open_agent_harness::autonomous::render_summary(&state, &session_path)
        );
        eprintln!("[oah] auto: this run already completed and verified — nothing to resume.");
        return Ok(0);
    }

    // Shared setup (provider, budgets, gates, registry).
    let run_args = auto_run_args(&args);
    let mut setup = setup(&run_args, false).await?;
    let cfg = open_agent_harness::config::load()?;

    // Tool-output index (toolindex.rs): auto mode attaches it by
    // default — long unattended runs are exactly where earlier
    // outputs scroll out of context. Off only by the explicit
    // word: `--no-tool-index` or `[context] tool_index = false`.
    if !args.no_tool_index && cfg.tool_index_setting() != Some(false) {
        let path = open_agent_harness::toolindex::path_for_session(&session_path);
        eprintln!(
            "[oah] auto: tool index: {} — tool results are indexed as they land; agents search them with search_outputs",
            path.display()
        );
        setup.tool_index_path = Some(path);
    }
    // budgets are the run's budgets (flags/config via setup).
    let cfg_auto = cfg.auto_caps()?;
    let mut caps = AutoCaps {
        max_rounds: args
            .max_rounds
            .or_else(|| cfg_auto.as_ref().and_then(|a| a.max_rounds))
            .unwrap_or(open_agent_harness::autonomous::DEFAULT_MAX_ROUNDS),
        max_track_attempts: args
            .max_attempts
            .or_else(|| cfg_auto.as_ref().and_then(|a| a.max_track_attempts))
            .unwrap_or(open_agent_harness::autonomous::DEFAULT_MAX_TRACK_ATTEMPTS),
        max_wall_secs: args
            .max_wall_secs
            .or_else(|| cfg_auto.as_ref().and_then(|a| a.max_wall_secs))
            .or(Some(open_agent_harness::autonomous::DEFAULT_MAX_WALL_SECS)),
        token_budget: setup.agent_config.token_budget,
        cost_budget_usd: setup.agent_config.cost_budget_usd,
    };
    // A zero cap from a flag is a hard error, not "no cap"
    // (fail-closed, the loop-mode rule) — validate() enforces it.
    if args.max_rounds == Some(0) {
        caps.max_rounds = 0;
    }
    if args.max_attempts == Some(0) {
        caps.max_track_attempts = 0;
    }
    if args.max_wall_secs == Some(0) {
        caps.max_wall_secs = Some(0);
    }
    caps.validate()?;

    let cwd = args
        .cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    if resuming {
        eprintln!(
            "[oah] auto: resuming {} — task: {}",
            session_path.display(),
            state.task
        );
    }
    eprintln!(
        "[oah] auto: running until done; caps: {} | session: {}",
        caps.describe(),
        session_path.display()
    );
    state.save(&state_path)?;

    let mut writer = SessionWriter::create(&session_path)?;
    let mut events = PrintEvents::new();
    let mut spans: Vec<Span> = Vec::new();
    // Whole-run spend: seeded from the saved state on a resume,
    // so the budgets bind across invocations of the same run.
    let mut budget = LoopBudget::new(caps.token_budget, caps.cost_budget_usd);
    budget.spent_tokens = state.spent_tokens;
    budget.spent_cost = state.spent_cost;

    // ---- resume: answer the pending ask before driving ----
    if resuming {
        // Crash-resume guard: with no pending ask (the known
        // paused state), an interrupted session tail means
        // the last recorded action may have already run
        // before the crash, while its track will simply
        // re-run. Warn and record the finding; auto workers
        // get fresh prompts, so this surfaces to the human
        // rather than into a replayed context.
        if state.ask.is_none() {
            if let Some(interrupted) = session::interrupted_tail(&session_path) {
                eprintln!("{}", interrupted.warning());
                eprintln!(
                    "[oah] auto: unfinished tracks will re-run — check the state above before letting side effects repeat"
                );
                let _ = writer.write_event(&interrupted.event());
                let _ = writer.write_event(&SessionEvent::Message {
                    message: interrupted.context_message(),
                });
            }
        }
        if let Some(ask) = state.ask.clone() {
            state.ask = None;
            match &ask {
                AutoAsk::StepBlock { track, block } => {
                    let lead = make_agent(&setup, &run_args);
                    let mut messages: Vec<Message> = Vec::new();
                    match resolve_pending_wait(block, true, &lead, &mut writer, &mut messages).await
                    {
                        Some(2) => {
                            // Still walled (or nobody answered):
                            // refresh the stored block from the
                            // session and stay paused.
                            if let Some(fresh) = session::pending_human_wait(&session_path) {
                                state.ask = Some(AutoAsk::StepBlock {
                                    track: track.clone(),
                                    block: fresh,
                                });
                            } else {
                                state.ask = Some(ask.clone());
                            }
                            state.status = AutoStatus::WaitingHuman;
                            state.save(&state_path)?;
                            eprintln!(
                                "[oah] auto: still waiting on a human — see the panel above."
                            );
                            return Ok(2);
                        }
                        Some(_) => {
                            state.status = AutoStatus::Incomplete;
                            state.stop_detail = Some("ended by the human at resume".to_string());
                            return auto_finalize(
                                &setup,
                                &run_args,
                                &mut state,
                                &state_path,
                                &session_path,
                                spans,
                                &budget,
                            );
                        }
                        None => {
                            state.reset_track(track);
                        }
                    }
                }
                AutoAsk::HumanOnlyTrack { track, .. } => match auto_ask_panel(&ask) {
                    WaitDecision::Done => {
                        state.complete_track(
                            track,
                            "",
                            Some("completed by the human out-of-band".to_string()),
                        );
                        let _ = writer.write_event(&SessionEvent::HumanWaitResolved {
                            resolution: "done".to_string(),
                        });
                    }
                    WaitDecision::Skip => {
                        state.drop_track(track, "dropped by the human at resume");
                        let _ = writer.write_event(&SessionEvent::HumanWaitResolved {
                            resolution: "skipped".to_string(),
                        });
                    }
                    WaitDecision::Abort => {
                        state.status = AutoStatus::Incomplete;
                        state.stop_detail = Some("ended by the human at resume".to_string());
                        return auto_finalize(
                            &setup,
                            &run_args,
                            &mut state,
                            &state_path,
                            &session_path,
                            spans,
                            &budget,
                        );
                    }
                },
                AutoAsk::GateDenied { track, .. } | AutoAsk::DecisionNeeded { track, .. } => {
                    match auto_ask_panel(&ask) {
                        WaitDecision::Done => {
                            state.reset_track(track);
                            let _ = writer.write_event(&SessionEvent::HumanWaitResolved {
                                resolution: "done".to_string(),
                            });
                        }
                        WaitDecision::Skip => {
                            state.drop_track(track, "dropped by the human at resume");
                            let _ = writer.write_event(&SessionEvent::HumanWaitResolved {
                                resolution: "skipped".to_string(),
                            });
                        }
                        WaitDecision::Abort => {
                            state.status = AutoStatus::Incomplete;
                            state.stop_detail = Some("ended by the human at resume".to_string());
                            return auto_finalize(
                                &setup,
                                &run_args,
                                &mut state,
                                &state_path,
                                &session_path,
                                spans,
                                &budget,
                            );
                        }
                    }
                }
            }
            state.status = AutoStatus::Running;
            state.stop_detail = None;
            state.save(&state_path)?;
        } else {
            state.status = AutoStatus::Running;
            state.save(&state_path)?;
        }
    }

    // ---- roles + providers (the orchestrate resolution) ----
    let single_model = args.single_model || setup.provider_id == "fake";
    if setup.provider_id == "fake" && !args.single_model {
        eprintln!("[oah] auto: note: the scripted fake provider is a single-model demo — the verifier is advisory-only, not independent.");
    }
    let pins = match &cfg.orchestrator {
        Some(section) => section.role_pins()?,
        None => open_agent_harness::orchestrator::RolePins::default(),
    };
    let roles = match open_agent_harness::orchestrator::resolve_roles_pinned(
        &setup.provider_id,
        &setup.model,
        &pins,
        single_model,
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "[oah] auto: WARNING: {e}; proceeding with a same-family verifier (advisory-only)"
            );
            open_agent_harness::orchestrator::resolve_roles_pinned(
                &setup.provider_id,
                &setup.model,
                &pins,
                true,
            )?
        }
    };
    for w in &roles.warnings {
        eprintln!("[oah] auto: warning: {w}");
    }
    let mut role_providers: std::collections::HashMap<(String, String), Arc<dyn Provider>> =
        std::collections::HashMap::new();
    role_providers.insert(
        (setup.provider_id.clone(), setup.model.clone()),
        setup.provider.clone(),
    );
    let planner_provider = build_role_provider(
        &mut role_providers,
        "planner",
        &roles.planner,
        &args.script,
        cfg.api_key.as_deref(),
    )
    .await?;
    let executor_provider = build_role_provider(
        &mut role_providers,
        "executor",
        &roles.executor,
        &args.script,
        cfg.api_key.as_deref(),
    )
    .await?;
    let verifier_provider = build_role_provider(
        &mut role_providers,
        "verifier",
        &roles.verifier,
        &args.script,
        cfg.api_key.as_deref(),
    )
    .await?;

    // ---- plan (round 1; skipped on a resume that has one) ----
    if state.plan.is_none() {
        eprintln!("[oah] auto: planning — decomposing the task into tracks");
        let planner = phase_agent(
            &setup,
            &run_args,
            phase_registry(&setup, Phase::Plan),
            Phase::Plan,
            "You are the Planner for an autonomous run. Read the task, inspect the workspace with read-only tools (read, grep, glob, ls), and decompose the work into a track graph. Do not write or edit files and do not run commands.".to_string(),
            single_model,
            false,
            planner_provider.clone(),
            roles.planner.model.clone(),
        );
        let plan_prompt = format!(
            "Plan this task for an autonomous run.\n\nTASK:\n{}\n\nThe harness will execute your plan with parallel worker subagents, retry failures with changed approaches, and verify the result against evidence — no human will answer questions mid-run, so decide ordinary questions yourself and record them as assumptions.\n\nBegin your reply with a short FINDINGS section: the key files, facts and gotchas you discovered while exploring. It is passed verbatim to every worker so they do not re-explore what you already read — write it for them, not as a diary.\n\nEnd your reply with a swarm plan as a fenced ```json block of the form {{\"tracks\": [{{\"name\": \"...\", \"task\": \"...\", \"owned_files\": [\"...\"], \"done_criteria\": \"...\", \"blocked_by\": [\"names of tracks that must finish first\"], \"human_only\": false}}], \"verifiers\": N}} with roughly one verifier per 2-4 workers. Only declare blocked_by for true dependencies; a track that is itself a human-only procedure (a credential step, a physical action, an approval only a person can give) gets \"human_only\": true. Also end your reply with a fenced ```json block of the form {{\"assumptions\": [\"what you assumed rather than verified\"]}} — do NOT return open questions; an unanswered question stalls the run, an assumption can be corrected later.\n\n{}",
            state.task,
            caps.model_note()
        );
        let mut plan_outcome = None;
        for attempt in 1..=2 {
            let out = planner
                .run(
                    "auto/plan",
                    vec![Message::user_text(plan_prompt.clone())],
                    Some(&mut writer),
                    &mut events,
                )
                .await?;
            budget.record(&out.usage, out.cost_usd);
            state.record_planner_spend(&out.usage, out.cost_usd);
            let mut span = Span::new("agent", "auto/plan");
            span.tokens_in = out.trace.spans.iter().map(|s| s.tokens_in).sum();
            span.tokens_out = out.trace.spans.iter().map(|s| s.tokens_out).sum();
            span.children = out.trace.spans.clone();
            span.meta = json!({ "stop": out.stop.as_str(), "attempt": attempt });
            spans.push(span);
            if out.stop == open_agent_harness::agent::AgentStop::Completed {
                plan_outcome = Some(out);
                break;
            }
            eprintln!(
                "[oah] auto: planner attempt {attempt} stopped ({}); {}",
                out.stop.as_str(),
                if attempt < 2 {
                    "retrying once"
                } else {
                    "giving up"
                }
            );
        }
        let Some(plan_outcome) = plan_outcome else {
            state.status = AutoStatus::Failed;
            state.stop_detail = Some("the planner did not complete after 2 attempts".to_string());
            return auto_finalize(
                &setup,
                &run_args,
                &mut state,
                &state_path,
                &session_path,
                spans,
                &budget,
            );
        };
        state.planner_digest =
            open_agent_harness::autonomous::extract_planner_digest(&plan_outcome.final_text, 6000);
        let notes = open_agent_harness::orchestrator::extract_plan_notes(&plan_outcome.final_text);
        state.assumptions = notes.assumptions.clone();
        if !notes.open_questions.is_empty() {
            // Auto mode never blocks on a planner question: the
            // questions are surfaced as assumptions (the planner
            // was instructed to decide), and the run proceeds.
            eprintln!(
                "[oah] auto: the planner returned {} open question(s); per autonomous mode they are treated as assumptions, not blockers:",
                notes.open_questions.len()
            );
            for q in &notes.open_questions {
                eprintln!("  - {q}");
                state
                    .assumptions
                    .push(format!("planner question decided by assumption: {q}"));
            }
        }
        if !state.assumptions.is_empty() {
            eprintln!("[oah] auto: planner assumptions (surfaced, not verified):");
            for a in &state.assumptions {
                eprintln!("  - {a}");
            }
        }
        let plan = match open_agent_harness::orchestrator::extract_swarm_plan(
            &plan_outcome.final_text,
        ) {
            Some(p) if p.validate().is_ok() => {
                eprintln!(
                    "[oah] auto: plan — {} track(s), {} verifier(s)",
                    p.worker_count(),
                    p.verifier_count()
                );
                p
            }
            _ => {
                eprintln!("[oah] auto: the planner produced no valid track plan — running the task as a single track");
                open_agent_harness::orchestrator::SwarmPlan {
                    tracks: vec![open_agent_harness::orchestrator::Track {
                        name: "task".to_string(),
                        task: state.task.clone(),
                        owned_files: Vec::new(),
                        done_criteria: "the task is complete".to_string(),
                        blocked_by: Vec::new(),
                        human_only: false,
                    }],
                    verifiers: 1,
                }
            }
        };
        state.set_plan(plan);
        state.save(&state_path)?;
        if let Some(plan) = &state.plan {
            let report = plan.frontier_report(
                &Default::default(),
                &Default::default(),
                &state
                    .tracks
                    .iter()
                    .filter(|t| t.status == TrackStatus::HumanBlocked)
                    .map(|t| t.name.clone())
                    .collect(),
            );
            eprint!(
                "{}",
                report
                    .render()
                    .replace("frontier report:", "[oah] auto: plan frontier:")
            );
        }
    }

    // ---- the driver loop ----
    let wall_exceeded = |caps: &AutoCaps| -> bool {
        caps.max_wall_secs
            .map(|max| invocation_started.elapsed().as_secs() >= max)
            .unwrap_or(false)
    };
    loop {
        // Cap checks before any further spend.
        if let Some(why) = budget.exhausted() {
            state.status = AutoStatus::CapStop;
            state.cap = Some(if why.starts_with("token") {
                "token budget".to_string()
            } else {
                "cost budget".to_string()
            });
            state.stop_detail = Some(why);
            break;
        }
        if wall_exceeded(&caps) {
            state.status = AutoStatus::CapStop;
            state.cap = Some("wall clock".to_string());
            state.stop_detail = Some(format!(
                "wall-clock cap of {}s reached",
                caps.max_wall_secs.unwrap_or(0)
            ));
            break;
        }
        if state.round > caps.max_rounds {
            state.status = AutoStatus::CapStop;
            state.cap = Some("rounds".to_string());
            state.stop_detail = Some(format!(
                "round cap of {} reached with the task not verified complete",
                caps.max_rounds
            ));
            break;
        }

        // Build waves for this round: the ready frontier runs
        // concurrently; failures retry in later waves.
        let plan_tracks: Vec<open_agent_harness::orchestrator::Track> = state
            .plan
            .as_ref()
            .map(|p| p.tracks.clone())
            .unwrap_or_default();
        let mut owned: Vec<String> = plan_tracks
            .iter()
            .flat_map(|t| t.owned_files.iter().cloned())
            .collect();
        owned.sort();
        owned.dedup();
        let build_registry = if owned.is_empty() {
            setup.registry.clone()
        } else {
            eprintln!(
                "[oah] auto: write scope enforced for workers: [{}]",
                owned.join(", ")
            );
            Arc::new(setup.registry.clone_with_scope(owned))
        };
        let mut budget_stop: Option<String> = None;
        while budget_stop.is_none() {
            let ready = state.ready();
            if ready.is_empty() {
                break;
            }
            if wall_exceeded(&caps) {
                budget_stop = Some(format!(
                    "wall-clock cap of {}s reached",
                    caps.max_wall_secs.unwrap_or(0)
                ));
                state.cap = Some("wall clock".to_string());
                break;
            }
            if let Some(why) = budget.exhausted() {
                state.cap = Some(
                    if why.starts_with("token") {
                        "token budget"
                    } else {
                        "cost budget"
                    }
                    .to_string(),
                );
                budget_stop = Some(why);
                break;
            }
            // The wave's coordinator is built per wave with the
            // budget that remains, so the per-run gate enforces
            // the whole-run total (the loop-mode pattern).
            let wave_setup =
                setup_with_budgets(&setup, budget.remaining_tokens(), budget.remaining_cost());
            let coordinator = {
                let mut c = phase_agent(
                    &wave_setup,
                    &run_args,
                    build_registry.clone(),
                    Phase::Build,
                    "You are the Executor. Carry out the build work: implement the change, using write/edit/bash as needed. Own the files listed in your track.".to_string(),
                    single_model,
                    true,
                    executor_provider.clone(),
                    roles.executor.model.clone(),
                );
                // Subtasks route individually when the router is
                // on (a phase-agent limit orchestrate keeps; auto
                // lifts it — every worker delegation is a fresh
                // routing decision, retries included).
                c.router = setup.router.clone();
                c.fallback = setup.fallback.clone();
                Arc::new(c)
            };
            let wave_no = spans
                .iter()
                .filter(|s| s.name.starts_with("auto/wave"))
                .count()
                + 1;
            eprintln!(
                "[oah] auto: round {} wave {}: {}",
                state.round,
                wave_no,
                ready.join(", ")
            );
            let mut handles = Vec::new();
            for name in &ready {
                let track = plan_tracks
                    .iter()
                    .find(|t| &t.name == name)
                    .cloned()
                    .expect("ready track exists in the plan");
                let prompt = auto_worker_prompt(&state, &track, &caps);
                let c = coordinator.clone();
                handles.push((
                    name.clone(),
                    tokio::spawn(async move {
                        let mut ev = NullEvents;
                        c.run_delegated("auto/build", &prompt, "auto wave", &mut ev)
                            .await
                            .map_err(|e| e.to_string())
                    }),
                ));
            }
            let mut wave_span = Span::new("agent", &format!("auto/wave-{}", wave_no));
            for (name, h) in handles {
                let r = match h.await {
                    Ok(r) => r,
                    Err(e) => Err(format!("worker task failed to join: {e}")),
                };
                match r {
                    Ok(o) => {
                        budget.record(&o.usage, o.cost_usd);
                        state.record_spend(&o.usage, o.cost_usd);
                        let mut span = Span::new("agent", &format!("auto/worker:{name}"));
                        span.tokens_in = o.trace.spans.iter().map(|s| s.tokens_in).sum();
                        span.tokens_out = o.trace.spans.iter().map(|s| s.tokens_out).sum();
                        span.children = o.trace.spans.clone();
                        span.meta = json!({ "stop": o.stop.as_str(), "steps": o.steps });
                        if o.stop != open_agent_harness::agent::AgentStop::Completed {
                            span.error = Some(match o.stop.detail() {
                                Some(d) => {
                                    format!("worker stopped: {} — {d}", o.stop.as_str())
                                }
                                None => format!("worker stopped: {}", o.stop.as_str()),
                            });
                        }
                        wave_span.children.push(span);
                        use open_agent_harness::agent::AgentStop as S;
                        match &o.stop {
                            S::Completed => {
                                eprintln!(
                                    "[oah] auto: worker '{name}': completed ({} steps)",
                                    o.steps
                                );
                                state.complete_track(&name, &o.text, None);
                            }
                            S::WaitingHuman(_) => {
                                if let Some(block) = auto_block_from_trace(&o.trace) {
                                    eprintln!(
                                        "[oah] auto: worker '{name}': paused on a human action — {}",
                                        block.instructions
                                    );
                                    let _ = writer.write_event(&SessionEvent::HumanWait {
                                        block: block.clone(),
                                    });
                                    state.human_block_track(
                                        &name,
                                        AutoAsk::StepBlock {
                                            track: name.clone(),
                                            block,
                                        },
                                        &o.text,
                                    );
                                } else {
                                    let exhausted = state.fail_track(
                                        &name,
                                        "waiting_human (no block recorded)",
                                        &o.text,
                                        caps.max_track_attempts,
                                    );
                                    // A wait with no recorded block is
                                    // itself a harness problem: the
                                    // operator cannot act on it.
                                    state.record_harness_issue(
                                        HarnessIssueKind::Other,
                                        Some(&name),
                                        "worker stopped waiting_human without a recorded block",
                                    );
                                    eprintln!(
                                        "[oah] auto: worker '{name}': stopped waiting_human without a recorded block — counted as a failed attempt{}",
                                        if exhausted { " (attempts exhausted)" } else { "" }
                                    );
                                }
                            }
                            S::TokenBudget | S::CostBudget => {
                                budget_stop = Some(format!(
                                    "worker '{name}' stopped on the {} budget",
                                    if matches!(o.stop, S::TokenBudget) {
                                        "token"
                                    } else {
                                        "cost"
                                    }
                                ));
                                state.cap = Some(
                                    if matches!(o.stop, S::TokenBudget) {
                                        "token budget"
                                    } else {
                                        "cost budget"
                                    }
                                    .to_string(),
                                );
                                state.fail_track(
                                    &name,
                                    o.stop.as_str(),
                                    &o.text,
                                    caps.max_track_attempts,
                                );
                            }
                            _ => {
                                let blocks = human_only_blocks_in_trace(&o.trace);
                                if !blocks.is_empty() {
                                    eprintln!(
                                        "[oah] auto: worker '{name}': blocked on human-only action(s): {}",
                                        blocks.join(", ")
                                    );
                                    state.human_block_track(
                                        &name,
                                        AutoAsk::GateDenied {
                                            track: name.clone(),
                                            subjects: blocks,
                                        },
                                        &o.text,
                                    );
                                } else {
                                    // The stop's own detail (the
                                    // provider's error text, the
                                    // breaker trip reason) is the
                                    // evidence — a bare label like
                                    // "provider_error" tells the
                                    // operator nothing, and an empty
                                    // worker text must not swallow it.
                                    // (Live dogfood 2026-12-10: three
                                    // quota deaths recorded no detail
                                    // anywhere in the auto state.)
                                    let detail = o.stop.detail().unwrap_or("").trim();
                                    let failure_text = if detail.is_empty() {
                                        o.text.clone()
                                    } else if o.text.trim().is_empty() {
                                        detail.to_string()
                                    } else {
                                        format!("{detail}\n{}", o.text)
                                    };
                                    // A failure that names the
                                    // environment (missing file, dead
                                    // credential, unreachable MCP
                                    // server, failing tool, provider
                                    // quota/outage) is recorded as a
                                    // harness issue, so the summary
                                    // separates it from the work failing.
                                    if let Some(kind) = classify_harness_issue(&format!(
                                        "{} {}",
                                        o.stop.as_str(),
                                        failure_text
                                    )) {
                                        state.record_harness_issue(
                                            kind,
                                            Some(&name),
                                            &failure_text,
                                        );
                                    }
                                    // A quota stop cannot be retried
                                    // away inside this run — escalate
                                    // to the human now instead of
                                    // burning the remaining attempts
                                    // (and their exploration tokens)
                                    // against the same wall.
                                    let quota =
                                        open_agent_harness::autonomous::is_quota_stop(
                                            &failure_text,
                                        );
                                    let exhausted = if quota {
                                        state.exhaust_track(
                                            &name,
                                            o.stop.as_str(),
                                            &failure_text,
                                        );
                                        true
                                    } else {
                                        state.fail_track(
                                            &name,
                                            o.stop.as_str(),
                                            &failure_text,
                                            caps.max_track_attempts,
                                        )
                                    };
                                    eprintln!(
                                        "[oah] auto: worker '{name}': {} (attempt {}/{}){}{}",
                                        o.stop.as_str(),
                                        state.track(&name).map(|t| t.attempts).unwrap_or(0),
                                        caps.max_track_attempts,
                                        if detail.is_empty() {
                                            String::new()
                                        } else {
                                            format!(
                                                " — {}",
                                                open_agent_harness::looping::tail(detail, 300)
                                                    .replace('\n', " ")
                                            )
                                        },
                                        if quota {
                                            " — provider quota exhausted; not retrying, escalating to a human"
                                        } else if exhausted {
                                            " — attempts exhausted, escalating"
                                        } else {
                                            " — will retry with a changed approach"
                                        }
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        // The delegated run itself failed (provider /
                        // transport): an environment problem by
                        // construction — classify it if the words
                        // name a sharper kind, else record it as a
                        // provider error.
                        let kind = classify_harness_issue(&e)
                            .unwrap_or(HarnessIssueKind::ProviderError);
                        state.record_harness_issue(kind, Some(&name), &e);
                        let exhausted =
                            if open_agent_harness::autonomous::is_quota_stop(&e) {
                                state.exhaust_track(&name, "provider_error", &e);
                                true
                            } else {
                                state.fail_track(
                                    &name,
                                    "provider_error",
                                    &e,
                                    caps.max_track_attempts,
                                )
                            };
                        eprintln!(
                            "[oah] auto: worker '{name}': FAILED — {e}{}",
                            if exhausted {
                                " (attempts exhausted)"
                            } else {
                                ""
                            }
                        );
                        let mut span = Span::new("agent", &format!("auto/worker:{name}"));
                        span.error = Some(e);
                        span.meta = json!({ "stop": "failed" });
                        wave_span.children.push(span);
                    }
                }
            }
            spans.push(wave_span);
            state.save(&state_path)?;
        }
        if let Some(why) = budget_stop {
            state.status = AutoStatus::CapStop;
            if state.cap.is_none() {
                state.cap = Some("budget".to_string());
            }
            state.stop_detail = Some(why);
            break;
        }

        // Nothing is ready: the state machine decides — verify,
        // wait for a human, or end honestly.
        match open_agent_harness::autonomous::next_step(&state) {
            NextStep::WaitHuman(ask) => {
                state.status = AutoStatus::WaitingHuman;
                state.stop_detail = Some(format!("waiting on a human: {}", ask.describe()));
                state.ask = Some(ask);
                break;
            }
            NextStep::Incomplete(why) => {
                state.status = AutoStatus::Incomplete;
                state.stop_detail = Some(why);
                break;
            }
            NextStep::Failed(why) => {
                state.status = AutoStatus::Failed;
                state.stop_detail = Some(why);
                break;
            }
            NextStep::Verify => {}
        }

        // ---- verification ----
        eprintln!("[oah] auto: all tracks done — verifying completion");
        let verify_setup =
            setup_with_budgets(&setup, budget.remaining_tokens(), budget.remaining_cost());
        let v = auto_verify(
            &verify_setup,
            &run_args,
            verifier_provider.clone(),
            &roles.verifier.model,
            single_model,
            &state,
            &args.check,
            &cfg.checks,
            &cwd,
            &mut events,
        )
        .await?;
        budget.record(&v.usage, v.cost_usd);
        state.record_spend(&v.usage, v.cost_usd);
        spans.extend(v.spans);
        state.verifications.push(VerifyRecord {
            round: state.round,
            source: v.source.clone(),
            passed: v.passed,
            summary: v.summary.clone(),
        });
        state.save(&state_path)?;
        if v.passed {
            eprintln!("[oah] auto: verification PASSED ({})", v.summary);
            state.status = AutoStatus::Complete;
            state.stop_detail = Some(format!("verification passed: {}", v.summary));
            break;
        }
        eprintln!(
            "[oah] auto: verification FAILED ({}) — replanning from the gaps",
            v.summary
        );
        // ---- replan from the gaps ----
        state.round += 1;
        if state.round > caps.max_rounds {
            state.status = AutoStatus::CapStop;
            state.cap = Some("rounds".to_string());
            state.stop_detail = Some(format!(
                "verification still failing after {} round(s); round cap {} reached",
                state.round - 1,
                caps.max_rounds
            ));
            break;
        }
        let plan_state_lines = state
            .tracks
            .iter()
            .map(|ts| {
                format!(
                    "- {} [{:?}] {}",
                    ts.name,
                    ts.status,
                    state
                        .plan
                        .as_ref()
                        .and_then(|p| p.tracks.iter().find(|t| t.name == ts.name))
                        .map(|t| t.task.clone())
                        .unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let replanner = phase_agent(
            &setup,
            &run_args,
            phase_registry(&setup, Phase::Plan),
            Phase::Plan,
            "You are the Planner for an autonomous run, replanning after a failed verification. Read-only tools only.".to_string(),
            single_model,
            false,
            planner_provider.clone(),
            roles.planner.model.clone(),
        );
        let replan_prompt = format!(
            "Replan the remaining work for an autonomous run.\n\nTASK:\n{}\n\nCURRENT PLAN STATE:\n{}\n\nVERIFICATION FAILED with these gaps:\n{}\n\nEnd your reply with a delta swarm plan as a fenced ```json block of the form {{\"tracks\": [{{\"name\": \"...\", \"task\": \"...\", \"owned_files\": [\"...\"], \"done_criteria\": \"...\", \"blocked_by\": [\"...\"], \"human_only\": false}}], \"verifiers\": N}}: tracks to ADD, or existing tracks to REDO (same name, revised task). Include only tracks that address the gaps — work already done stays done unless a gap names it.",
            state.task, plan_state_lines, v.gaps
        );
        let mut merged = false;
        match replanner
            .run(
                "auto/replan",
                vec![Message::user_text(replan_prompt)],
                Some(&mut writer),
                &mut events,
            )
            .await
        {
            Ok(out) => {
                budget.record(&out.usage, out.cost_usd);
                state.record_planner_spend(&out.usage, out.cost_usd);
                let mut span = Span::new("agent", "auto/replan");
                span.tokens_in = out.trace.spans.iter().map(|s| s.tokens_in).sum();
                span.tokens_out = out.trace.spans.iter().map(|s| s.tokens_out).sum();
                span.children = out.trace.spans.clone();
                span.meta = json!({ "stop": out.stop.as_str(), "round": state.round });
                spans.push(span);
                if let Some(delta) =
                    open_agent_harness::orchestrator::extract_swarm_plan(&out.final_text)
                {
                    match state.merge_delta(&delta) {
                        Ok(touched) => {
                            eprintln!(
                                "[oah] auto: replanned — {} track(s) added or redone: {}",
                                touched.len(),
                                touched.join(", ")
                            );
                            merged = true;
                        }
                        Err(e) => {
                            eprintln!("[oah] auto: replan merge rejected ({e}); falling back to a fix-up track");
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("[oah] auto: replan run failed ({e}); falling back to a fix-up track");
            }
        }
        if !merged {
            let fixup =
                open_agent_harness::autonomous::fixup_track(state.round, &state.task, &v.gaps);
            let delta = open_agent_harness::orchestrator::SwarmPlan {
                tracks: vec![fixup],
                verifiers: 1,
            };
            match state.merge_delta(&delta) {
                Ok(touched) => {
                    eprintln!("[oah] auto: fix-up track added: {}", touched.join(", "));
                }
                Err(e) => {
                    state.status = AutoStatus::Failed;
                    state.stop_detail = Some(format!("could not merge a fix-up track: {e}"));
                    break;
                }
            }
        }
        state.save(&state_path)?;
    }

    auto_finalize(
        &setup,
        &run_args,
        &mut state,
        &state_path,
        &session_path,
        spans,
        &budget,
    )
}

/// Close out an autonomous run: persist the state, write the
/// run's trace (status + `auto` meta + the `human_wait` meta when
/// paused, so lessons/outcomes/artifacts treat it like any other
/// run), emit the handoff wizard for procedure-shaped asks,
/// print the stdout summary, and return the exit code (0 only on
/// verified completion).
fn auto_finalize(
    setup: &Setup,
    run_args: &RunArgs,
    state: &mut AutoState,
    state_path: &Path,
    session_path: &Path,
    spans: Vec<Span>,
    budget: &open_agent_harness::looping::LoopBudget,
) -> Result<i32> {
    state.spent_tokens = budget.spent_tokens;
    state.spent_cost = budget.spent_cost;
    state.save(state_path)?;

    let mut builder = TraceBuilder::new("auto/run", &setup.model);
    builder.trace.meta["provider"] = json!(setup.provider_id);
    builder.trace.meta["auto"] = json!({
        "status": state.status.as_str(),
        "rounds": state.round,
        "cap": state.cap,
        "stop_detail": state.stop_detail,
        "tracks": state.tracks.iter().map(|t| json!({
            "name": t.name,
            "status": format!("{:?}", t.status),
            "attempts": t.attempts,
            "note": t.note,
        })).collect::<Vec<_>>(),
        "verifications": state.verifications.iter().map(|v| json!({
            "round": v.round,
            "source": v.source,
            "passed": v.passed,
            "summary": v.summary,
        })).collect::<Vec<_>>(),
        "assumptions": state.assumptions,
    });
    if let Some(ask) = &state.ask {
        let (command, action) = ask.human_wait_pair();
        builder.trace.meta["human_wait"] = HumanBlock {
            tool: "auto".to_string(),
            command,
            input: json!({}),
            instructions: action,
            reason: format!("auto ask: {}", ask.track()),
            detail: state.stop_detail.clone().unwrap_or_default(),
        }
        .to_json();
        builder.trace.meta["auto_ask"] = serde_json::to_value(ask).unwrap_or(json!(null));
    }
    for span in spans {
        builder.push(span);
    }
    let summary_text = open_agent_harness::autonomous::render_summary(state, session_path);
    let trace = builder.finish(
        state.status.trace_status(),
        json!(summary_text),
        budget.spent_cost.is_none(),
    );
    let tp = trace_path(run_args)?;
    std::fs::write(&tp, trace.to_json())?;
    eprintln!("[oah] trace (OpenAgentEval format): {}", tp.display());
    record_run_in_graph_and_memory(&trace, session_path);
    capture_lessons(&trace, None);
    capture_outcome(&trace, None);
    capture_artifact(&trace, None, Vec::new());

    // Procedure-shaped asks get the staged handoff wizard, like
    // the loop's human-only stop and the orchestrate gate blocks.
    if let Some(ask) = &state.ask {
        let wizard_worthy = matches!(
            ask,
            AutoAsk::HumanOnlyTrack { .. } | AutoAsk::GateDenied { .. }
        );
        if wizard_worthy {
            let (command, _) = ask.human_wait_pair();
            let cwd = run_args
                .cwd
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            match open_agent_harness::wizard::emit_handoff_wizard(
                &[command],
                &open_agent_harness::wizard::resume_command(),
                &cwd,
                "oah-wizard-auto.sh",
            ) {
                Ok(path) => eprintln!(
                    "[oah] auto: handoff wizard: {} — walk it to do the human stages, then resume",
                    path.display()
                ),
                Err(e) => eprintln!("[oah] warning: could not emit handoff wizard: {e}"),
            }
        }
    }

    print!("{summary_text}");
    Ok(if state.status.success() { 0 } else { 2 })
}

// ---------------- orchestrate ----------------

/// Build the `RunArgs` the shared `setup()` needs from orchestrate flags.
fn orchestrate_run_args(args: &OrchestrateArgs) -> RunArgs {
    RunArgs {
        task: Some(args.task.clone()),
        provider: args.provider.clone(),
        model: args.model.clone(),
        base_url: None,
        spec: None,
        require_spec: false,
        max_steps: args.max_steps,
        budget_tokens: args.budget_tokens,
        budget_cost: args.budget_cost,
        session: None,
        resume: None,
        trace_out: args.trace_out.clone(),
        eval: false,
        stream: false,
        approve_all: false,
        ask: false,
        cwd: args.cwd.clone(),
        script: args.script.clone(),
        single_model: args.single_model,
        sandbox: None,
        scope: Vec::new(),
        plan: false,
        no_checkpoints: false,
        no_code_index: false,
        until_done: false,
        lean: false,
                standard: false,
        bash_only: false,
        scratchpad: false,
        tool_index: false,
        self_manage: false,
    }
}

/// A registry that enforces a phase's tool policy: every tool the
/// phase does not allow is added to the human-only list, so the gate
/// (deny in non-interactive runs) refuses the call and the refusal
/// comes back as a tool error. This is the second layer: the tool
/// *definitions* offered to the model are also filtered by
/// `AgentConfig::tool_allowlist` (see `phase_agent`), so the model
/// never sees a disallowed tool in the first place.
fn phase_registry(setup: &Setup, phase: Phase) -> Arc<ToolRegistry> {
    let mut reg = ToolRegistry::new(setup.registry.gate.clone());
    reg.human_only = setup.registry.human_only.clone();
    reg.result_max_chars = setup.registry.result_max_chars;
    reg.write_scope = setup.registry.write_scope.clone();
    for name in ALL_TOOLS {
        if !ToolPolicy::is_allowed(phase, name) {
            reg.human_only.push(name.to_string());
        }
    }
    Arc::new(reg)
}

/// One phase's agent: the role's provider/model (the shared setup
/// provider unless a per-role pin overrode it), the phase's
/// registry, and a role system prompt. Read-only phases get no
/// subagents, so the `task` tool is not offered to them at all.
/// The phase's tool policy is also applied as a definition
/// allowlist, so the model is only offered the tools the phase
/// allows.
fn phase_agent(
    setup: &Setup,
    args: &RunArgs,
    registry: Arc<ToolRegistry>,
    phase: Phase,
    system_prompt: String,
    single_model: bool,
    allow_subagents: bool,
    provider: Arc<dyn Provider>,
    model: String,
) -> Agent {
    let mut cfg = setup.agent_config.clone();
    cfg.system_prompt = Some(system_prompt);
    cfg.single_model = single_model;
    cfg.enable_subagents = allow_subagents;
    cfg.tool_allowlist = Some(
        ToolPolicy::allowed_tools(phase)
            .iter()
            .map(|s| s.to_string())
            .collect(),
    );
    // Tool-output index (toolindex.rs): when the caller attached
    // an index to the setup (auto mode), the phase agent records
    // into it and may search it — the search tool is read-only
    // (it reads the session's own store), so it joins every
    // phase's list here rather than in the shared phase policy.
    if phase == Phase::Plan {
        // Planning is read-heavy: every file read is re-sent on
        // each following step. Give the planner the context meter
        // + prune tool and compact earlier, so exploration output
        // is dropped once distilled instead of riding at full
        // price for the whole plan.
        cfg.self_manage_context = true;
        cfg.compact_threshold = cfg.compact_threshold.min(0.5);
    }
    cfg.tool_index = setup.tool_index_path.clone();
    if cfg.tool_index.is_some() {
        if let Some(list) = &mut cfg.tool_allowlist {
            list.push(open_agent_harness::toolindex::TOOL_INDEX_TOOL_NAME.to_string());
        }
    }
    let mut agent = Agent::new(provider, model, registry, cfg);
    if let Some(cwd) = &args.cwd {
        agent.tool_ctx.cwd = cwd.clone();
    }
    agent.tool_ctx.sandbox = setup.sandbox.clone();
    agent.hooks = setup.hooks.clone();
    agent
}

/// The resolved roles as trace-meta JSON: which provider/model
/// served each role, recorded on the build trace so a graded run
/// shows the assignment it actually ran under.
fn roles_meta(roles: &open_agent_harness::orchestrator::ResolvedRoles) -> serde_json::Value {
    let rc = |r: &open_agent_harness::orchestrator::RoleConfig| {
        serde_json::json!({"provider": r.provider, "model": r.model})
    };
    serde_json::json!({
        "planner": rc(&roles.planner),
        "executor": rc(&roles.executor),
        "verifier": rc(&roles.verifier),
        "critic": roles.critic.as_ref().map(rc),
    })
}

/// Build (or fetch from the cache) the provider serving one
/// orchestrator role. A build failure is a hard error naming the
/// role — a pinned model that cannot be built must never silently
/// fall back to the default model.
async fn build_role_provider(
    cache: &mut std::collections::HashMap<(String, String), Arc<dyn Provider>>,
    role: &str,
    rc: &open_agent_harness::orchestrator::RoleConfig,
    script: &Option<PathBuf>,
    cfg_api_key: Option<&str>,
) -> Result<Arc<dyn Provider>> {
    let key = (rc.provider.clone(), rc.model.clone());
    if let Some(p) = cache.get(&key) {
        return Ok(p.clone());
    }
    let built = build_named_provider(&rc.provider, script, cfg_api_key)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "orchestrator role '{role}': could not build provider for {}/{}: {e}",
                rc.provider,
                rc.model
            )
        })?;
    cache.insert(key, built.clone());
    Ok(built)
}

/// Parse a verifier/critic run's verdict from its final text:
/// `Some(true)` = VERDICT: PASS on a completed run, `Some(false)`
/// = VERDICT: BLOCK, `None` = no usable verdict (the Ship gate
/// treats that as missing Review evidence).
fn verdict_of(out: &open_agent_harness::agent::RunOutcome) -> Option<bool> {
    let verdict = out.final_text.to_uppercase();
    if out.stop == open_agent_harness::agent::AgentStop::Completed
        && verdict.contains("VERDICT: PASS")
    {
        Some(true)
    } else if verdict.contains("VERDICT: BLOCK") {
        Some(false)
    } else {
        None
    }
}

/// The outcome of a swarm build (see [`run_swarm_build`]).
struct SwarmBuild {
    /// All workers' outputs, one section per track.
    combined_text: String,
    total_steps: usize,
    /// Per-verifier verdicts, aligned with `assign_verifiers`.
    /// Empty when the swarm stopped before verification.
    verdicts: Vec<Option<bool>>,
    /// Set when the swarm stopped early (a worker stopped —
    /// including on a budget — or the swarm total crossed the
    /// run budget). The build is then incomplete and the run
    /// stops before the test phase.
    stopped: Option<open_agent_harness::agent::AgentStop>,
    stop_detail: String,
    budget_stop: bool,
    /// The build-phase trace: one `swarm/build` agent span with a
    /// child agent span per worker and per verifier, each nesting
    /// that child's own trace spans.
    trace: Trace,
}

/// The swarm build: fan the plan's tracks out to worker subagents
/// (delegated child runs off one executor-phase coordinator —
/// the same machinery, caps, and depth rules as the `task` tool),
/// then fan verification out to the plan's verifier agents, each
/// reviewing its assigned workers' outputs in fresh context.
///
/// Workers run concurrently (tokio tasks over a shared
/// coordinator). Budgets bind twice: per child (the subagent caps
/// and the run's budget values apply inside each child run) and
/// across the swarm (the summed usage is checked against the run
/// budgets before verification starts). A budget stop in any
/// child stops the swarm and is recorded in the trace meta; the
/// swarm never proceeds to verification on partial work.
async fn run_swarm_build(
    setup: &Setup,
    run_args: &RunArgs,
    roles: &open_agent_harness::orchestrator::ResolvedRoles,
    executor_provider: Arc<dyn Provider>,
    verifier_provider: Arc<dyn Provider>,
    plan: &open_agent_harness::orchestrator::SwarmPlan,
    contract: &BuildContract,
    task: &str,
    single_model: bool,
    events: &mut PrintEvents,
    build_registry: Arc<ToolRegistry>,
) -> Result<SwarmBuild> {
    let su = ui::out();
    if su.rich {
        println!(
            "{}",
            su.rule(Some(&format!(
                "swarm · {} worker(s), {} verifier(s)",
                plan.worker_count(),
                plan.verifier_count()
            )))
        );
    } else {
        println!(
            "[oah orchestrate] swarm: {} worker(s), {} verifier(s)",
            plan.worker_count(),
            plan.verifier_count()
        );
    }
    // The coordinator is an executor-phase agent that never runs
    // its own loop — it exists so every worker is a delegated
    // child run with the subagent caps and depth rules, and so
    // each delegation lands in the delegation log.
    let coordinator = Arc::new(phase_agent(
        setup,
        run_args,
        build_registry,
        Phase::Build,
        "You are the Executor. Carry out the build contract: implement the change, using write/edit/bash as needed. Own the files listed in the contract.".to_string(),
        single_model,
        true,
        executor_provider.clone(),
        roles.executor.model.clone(),
    ));
    // Frontier scheduling: run the ready frontier (blockers all
    // done) concurrently, recompute after each wave. A worker the
    // human-only gate stopped marks its track human-blocked —
    // surfaced in the frontier report, never retried; tracks
    // declared human_only are never spawned at all.
    let mut results: Vec<
        Option<std::result::Result<open_agent_harness::agent::DelegatedOutcome, String>>,
    > = plan.tracks.iter().map(|_| None).collect();
    let mut done: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut failed: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut human_blocked: std::collections::HashSet<String> = std::collections::HashSet::new();
    for t in &plan.tracks {
        if t.human_only {
            human_blocked.insert(t.name.clone());
            if su.rich {
                println!(
                    "  {} track '{}': {}",
                    su.mark(ui::Glyph::Blocked, ui::Role::Warn),
                    t.name,
                    su.paint(
                        ui::Role::Warn,
                        "human-only — waiting on a human, no worker spawned"
                    )
                );
            } else {
                println!(
                    "[oah orchestrate] swarm track '{}': human-only — waiting on a human, no worker spawned",
                    t.name
                );
            }
        }
    }
    let mut wave = 0usize;
    let mut total_usage = Usage::default();
    let mut total_cost: Option<f64> = Some(0.0);
    let mut total_steps = 0usize;
    let mut stopped: Option<open_agent_harness::agent::AgentStop> = None;
    let mut stop_detail = String::new();
    let mut budget_stop = false;
    loop {
        if stopped.is_some() {
            break;
        }
        let ready: Vec<usize> = plan
            .ready_indices(&done)
            .into_iter()
            .filter(|&i| results[i].is_none())
            .collect();
        if ready.is_empty() {
            break;
        }
        wave += 1;
        let wave_started = std::time::Instant::now();
        if su.rich {
            let names: Vec<&str> = ready.iter().map(|&i| plan.tracks[i].name.as_str()).collect();
            println!(
                "  {} wave {wave}: {}",
                su.mark(ui::Glyph::Dot, ui::Role::Accent),
                su.paint(ui::Role::Dim, &names.join(", "))
            );
        }
        let mut handles = Vec::new();
        for &i in &ready {
            let track = &plan.tracks[i];
            let c = coordinator.clone();
            let owned = if track.owned_files.is_empty() {
                "(none declared)".to_string()
            } else {
                track.owned_files.join(", ")
            };
            let prompt = format!(
                "You are a swarm worker implementing one track of a larger task.\n\nOVERALL TASK:\n{task}\n\nBUILD CONTRACT:\n{}\n\nYOUR TRACK: {}\n{}\nOwned files: {}\nDone criteria: {}\n\nImplement only your track. When finished, summarize what you did and how the done criteria are met.",
                contract.to_markdown(),
                track.name,
                track.task,
                owned,
                track.done_criteria
            );
            handles.push((
                i,
                tokio::spawn(async move {
                    let mut ev = NullEvents;
                    c.run_delegated("orchestrate/build", &prompt, "swarm fan-out", &mut ev)
                        .await
                        .map_err(|e| e.to_string())
                }),
            ));
        }
        for (i, h) in handles {
            let track = &plan.tracks[i];
            let r = match h.await {
                Ok(r) => r,
                Err(e) => Err(format!("worker task failed to join: {e}")),
            };
            match &r {
                Ok(o) => {
                    total_usage.add(&o.usage);
                    match (total_cost, o.cost_usd) {
                        (Some(acc), Some(c)) => total_cost = Some(acc + c),
                        _ => total_cost = None,
                    }
                    total_steps += o.steps;
                    if su.rich {
                        let (glyph, role) =
                            if o.stop == open_agent_harness::agent::AgentStop::Completed {
                                (ui::Glyph::Check, ui::Role::Success)
                            } else {
                                (ui::Glyph::Warn, ui::Role::Warn)
                            };
                        println!(
                            "    {} worker '{}': {} ({} steps) {}",
                            su.mark(glyph, role),
                            track.name,
                            o.stop.as_str(),
                            o.steps,
                            su.paint(
                                ui::Role::Faint,
                                &format!("· {}", ui::human_duration(wave_started.elapsed()))
                            )
                        );
                    } else {
                        println!(
                            "[oah orchestrate] swarm worker '{}': {} ({} steps)",
                            track.name,
                            o.stop.as_str(),
                            o.steps
                        );
                    }
                    if o.stop == open_agent_harness::agent::AgentStop::Completed {
                        done.insert(track.name.clone());
                    } else {
                        let blocks = human_only_blocks_in_trace(&o.trace);
                        if !blocks.is_empty() {
                            human_blocked.insert(track.name.clone());
                            if su.rich {
                                println!(
                                    "    {} worker '{}': blocked on human-only action(s): {}",
                                    su.mark(ui::Glyph::Blocked, ui::Role::Warn),
                                    track.name,
                                    blocks.join(", ")
                                );
                            } else {
                                println!(
                                    "[oah orchestrate] swarm worker '{}': blocked on human-only action(s): {}",
                                    track.name,
                                    blocks.join(", ")
                                );
                            }
                        } else {
                            failed.insert(track.name.clone());
                        }
                        if stopped.is_none() {
                            budget_stop = matches!(
                                o.stop,
                                open_agent_harness::agent::AgentStop::TokenBudget
                                    | open_agent_harness::agent::AgentStop::CostBudget
                            );
                            stop_detail = format!(
                                "worker '{}' stopped ({})",
                                track.name,
                                o.stop.as_str()
                            );
                            stopped = Some(o.stop.clone());
                        }
                    }
                }
                Err(e) => {
                    if su.rich {
                        println!(
                            "    {} worker '{}': {}",
                            su.mark(ui::Glyph::Cross, ui::Role::Danger),
                            track.name,
                            su.paint(ui::Role::Danger, &format!("FAILED — {e}"))
                        );
                    } else {
                        println!("[oah orchestrate] swarm worker '{}': FAILED — {e}", track.name);
                    }
                    failed.insert(track.name.clone());
                    if stopped.is_none() {
                        stop_detail = format!("worker '{}' failed: {e}", track.name);
                        stopped = Some(open_agent_harness::agent::AgentStop::ProviderError(
                            e.clone(),
                        ));
                    }
                }
            }
            results[i] = Some(r);
        }
    }
    // If the frontier stalled with work unrun because it waits on
    // a human, that — not a worker failure — is the stop reason.
    if stopped.is_none() && !human_blocked.is_empty() {
        let unrun = plan.tracks.iter().filter(|t| {
            !done.contains(&t.name) && !failed.contains(&t.name)
        }).count();
        if unrun > 0 {
            stop_detail = format!(
                "frontier stalled: {} track(s) wait on a human ({}); {} track(s) never ran",
                human_blocked.len(),
                human_blocked.iter().cloned().collect::<Vec<_>>().join(", "),
                unrun
            );
            stopped = Some(open_agent_harness::agent::AgentStop::Stopped);
        }
    }
    let frontier = plan.frontier_report(&done, &failed, &human_blocked);
    print!("{}", frontier.render());
    // The run budget binds the swarm as a whole, not just each
    // child: summed usage is checked before verification starts.
    if stopped.is_none() {
        if let Some(tb) = setup.agent_config.token_budget {
            if total_usage.total() > tb {
                stopped = Some(open_agent_harness::agent::AgentStop::TokenBudget);
                budget_stop = true;
                stop_detail = format!(
                    "swarm total {} tokens exceeds the run token budget {tb}",
                    total_usage.total()
                );
            }
        }
        if let (Some(cb), Some(tc)) = (setup.agent_config.cost_budget_usd, total_cost) {
            if tc > cb {
                stopped = Some(open_agent_harness::agent::AgentStop::CostBudget);
                budget_stop = true;
                stop_detail =
                    format!("swarm total cost {tc:.4} exceeds the run cost budget {cb:.4}");
            }
        }
    }

    let combined_text = plan
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| match &results[i] {
            Some(Ok(o)) => format!("### Track {} ({})\n{}", t.name, o.stop.as_str(), o.text),
            Some(Err(e)) => format!("### Track {} (failed)\n(worker failed: {e})", t.name),
            None => format!(
                "### Track {} (never ran)\n(never ran: blocked — see the frontier report)",
                t.name
            ),
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    // Verification fan-out — only over complete work.
    let assignment = open_agent_harness::orchestrator::assign_verifiers(plan);
    let mut verdicts: Vec<Option<bool>> = Vec::new();
    let mut verifier_spans: Vec<Span> = Vec::new();
    if stopped.is_none() {
        for (j, group) in assignment.iter().enumerate() {
            if group.is_empty() {
                verdicts.push(None);
                continue;
            }
            let sections = group
                .iter()
                .map(|&i| {
                    let t = &plan.tracks[i];
                    let body = match &results[i] {
                        Some(Ok(o)) => o.text.clone(),
                        Some(Err(e)) => format!("(worker failed: {e})"),
                        None => "(worker never ran)".to_string(),
                    };
                    format!(
                        "### Track {}\nTask: {}\nDone criteria: {}\n\nWorker output:\n{}",
                        t.name, t.task, t.done_criteria, body
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            let verifier = phase_agent(
                setup,
                run_args,
                phase_registry(setup, Phase::Review),
                Phase::Review,
                "You are a swarm Verifier, a fresh reviewer who did not write this code. Read the assigned workers' outputs, check each against its track's done criteria and the build contract's proof, and end with exactly one line: 'VERDICT: PASS' or 'VERDICT: BLOCK' with the reason. Read-only tools only.".to_string(),
                single_model,
                false,
                verifier_provider.clone(),
                roles.verifier.model.clone(),
            );
            let out = verifier
                .run(
                    &format!("orchestrate/swarm-review-{j}"),
                    vec![Message::user_text(format!(
                        "Verify these swarm workers' outputs.\n\nOVERALL TASK:\n{task}\n\nBUILD CONTRACT:\n{}\n\nASSIGNED WORK:\n{}",
                        contract.to_markdown(),
                        sections
                    ))],
                    None,
                    events,
                )
                .await?;
            print_outcome(&out, events.streamed, setup.agent_config.cost_budget_usd, None);
            total_usage.add(&out.usage);
            match (total_cost, out.cost_usd) {
                (Some(acc), Some(c)) => total_cost = Some(acc + c),
                _ => total_cost = None,
            }
            total_steps += out.steps;
            verdicts.push(verdict_of(&out));
            let mut span = Span::new("agent", &format!("swarm/verifier:{j}"));
            span.tokens_in = out.trace.spans.iter().map(|s| s.tokens_in).sum();
            span.tokens_out = out.trace.spans.iter().map(|s| s.tokens_out).sum();
            span.children = out.trace.spans;
            span.meta = json!({
                "tracks": group.iter().map(|&i| plan.tracks[i].name.clone()).collect::<Vec<_>>(),
                "verdict": verdicts.last().copied().flatten(),
            });
            verifier_spans.push(span);
        }
    }

    // Assemble the build trace: one swarm span, workers and
    // verifiers nested under it, the whole fan-out in meta.
    let mut builder = TraceBuilder::new("orchestrate/build", &roles.executor.model);
    builder.trace.meta["provider"] = json!(executor_provider.id());
    builder.trace.meta["roles"] = roles_meta(roles);
    builder.trace.meta["swarm"] = json!({
        "tracks": plan.tracks.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
        "verifiers": plan.verifier_count(),
        "assignment": assignment,
        "worker_stops": plan.tracks.iter().enumerate().map(|(i, t)| {
            let stop = match &results[i] {
                Some(Ok(o)) => o.stop.as_str().to_string(),
                Some(Err(_)) => "failed".to_string(),
                None => "never_ran".to_string(),
            };
            (t.name.clone(), stop)
        }).collect::<std::collections::HashMap<_, _>>(),
        "frontier": serde_json::to_value(&frontier).unwrap_or(json!(null)),
        "verdicts": verdicts,
        "budget_stop": budget_stop,
        "stopped": stopped.as_ref().map(|s| s.as_str()),
        "stop_detail": stop_detail,
    });
    let mut swarm_span = Span::new("agent", "swarm/build");
    swarm_span.tokens_in = total_usage.input_tokens;
    swarm_span.tokens_out = total_usage.output_tokens;
    if let Some(s) = &stopped {
        swarm_span.error = Some(format!("{}: {}", s.as_str(), stop_detail));
    }
    for (i, track) in plan.tracks.iter().enumerate() {
        let mut span = Span::new("agent", &format!("swarm/worker:{}", track.name));
        match &results[i] {
            Some(Ok(o)) => {
                span.tokens_in = o.trace.spans.iter().map(|s| s.tokens_in).sum();
                span.tokens_out = o.trace.spans.iter().map(|s| s.tokens_out).sum();
                span.children = o.trace.spans.clone();
                if o.stop != open_agent_harness::agent::AgentStop::Completed {
                    span.error = Some(format!("worker stopped: {}", o.stop.as_str()));
                }
                span.meta = json!({"stop": o.stop.as_str(), "steps": o.steps});
            }
            Some(Err(e)) => {
                span.error = Some(e.clone());
                span.meta = json!({"stop": "failed"});
            }
            None => {
                span.meta = json!({"stop": "never_ran"});
            }
        }
        swarm_span.children.push(span);
    }
    swarm_span.children.extend(verifier_spans);
    builder.push(swarm_span);
    let status = if stopped.is_some() {
        "incomplete"
    } else {
        "completed"
    };
    let trace = builder.finish(status, json!(combined_text), total_cost.is_none());
    Ok(SwarmBuild {
        combined_text,
        total_steps,
        verdicts,
        stopped,
        stop_detail,
        budget_stop,
        trace,
    })
}

/// The orchestrate phase timeline: plan → build → test →
/// review → ship, with phases before `current` checked, the
/// current one dotted in accent, and the rest hollow. Used by
/// the phase-plan print and each phase header (rich mode only).
fn phase_timeline(u: ui::Ui, current: Option<usize>) -> String {
    const PHASES: [&str; 5] = ["plan", "build", "test", "review", "ship"];
    let mut parts: Vec<String> = Vec::new();
    for (i, name) in PHASES.iter().enumerate() {
        let cell = match current {
            Some(c) if i < c => format!(
                "{} {}",
                u.mark(ui::Glyph::Check, ui::Role::Success),
                u.paint(ui::Role::Success, name)
            ),
            Some(c) if i == c => format!(
                "{} {}",
                u.mark(ui::Glyph::Dot, ui::Role::Accent),
                u.paint(ui::Role::Accent, name)
            ),
            _ => format!(
                "{} {}",
                u.mark(ui::Glyph::HollowDot, ui::Role::Faint),
                u.paint(ui::Role::Faint, name)
            ),
        };
        parts.push(cell);
    }
    parts.join(&u.paint(ui::Role::Faint, " ── "))
}

/// A phase header for orchestrate (rich mode): a rule naming
/// the phase plus the timeline strip beneath it.
fn phase_header(u: ui::Ui, idx: usize, name: &str, note: &str) -> String {
    format!(
        "{}\n{}",
        u.rule(Some(&format!("phase {}/5 · {name}{note}", idx + 1))),
        phase_timeline(u, Some(idx))
    )
}

async fn cmd_orchestrate(args: OrchestrateArgs) -> Result<i32> {
    let task = args.task.clone();

    // 1. Build contract: load + validate, or build a minimal one.
    let contract = match &args.contract {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading contract {}", path.display()))?;
            let c = BuildContract::parse(&text)?;
            c.validate()?;
            println!("[oah orchestrate] build contract loaded from {} — valid", path.display());
            c
        }
        None => {
            println!("[oah orchestrate] no --contract given; using a minimal contract built from the task");
            BuildContract {
                result: task.clone(),
                inputs: vec![task.clone()],
                constraints: vec![
                    "Keep diffs focused; do not break existing tests.".to_string(),
                ],
                ownership: vec![("task output".to_string(), "executor".to_string())],
                proof: vec![
                    "executor run completes".to_string(),
                    "verifier reports VERDICT: PASS".to_string(),
                ],
                assumptions: vec![],
                open_questions: vec![],
                testing_decisions: vec![],
                out_of_scope: vec![],
                testing_decisions_present: false,
                out_of_scope_present: false,
            }
        }
    };
    contract.validate()?;
    contract.validate_spec_sections(args.require_spec).with_context(|| {
        "contract section check (--require-spec)".to_string()
    })?;

    // 2. Shared setup (provider, budgets, gates). The fake provider is
    // a single-model demo by construction: its verifier is advisory-only.
    let run_args = orchestrate_run_args(&args);
    let setup = setup(&run_args, false).await?;
    let single_model = args.single_model || setup.provider_id == "fake";
    if setup.provider_id == "fake" && !args.single_model {
        eprintln!("[oah orchestrate] note: the scripted fake provider is a single-model demo — the verifier is advisory-only, not independent.");
    }
    // Per-role model pins ([orchestrator] in oah.toml). A malformed
    // pin is a hard config error; a pin whose provider cannot be
    // built fails startup naming the role (below). Precedence:
    // explicit pin > router pick > primary/default — the router
    // does not route orchestrate phase agents today, so a pin is
    // the only override here.
    let cfg = open_agent_harness::config::load()?;
    let pins = match &cfg.orchestrator {
        Some(section) => section.role_pins()?,
        None => open_agent_harness::orchestrator::RolePins::default(),
    };
    let roles = match open_agent_harness::orchestrator::resolve_roles_pinned(
        &setup.provider_id,
        &setup.model,
        &pins,
        single_model,
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[oah orchestrate] WARNING: {e}; proceeding with a same-family verifier (advisory-only)");
            open_agent_harness::orchestrator::resolve_roles_pinned(
                &setup.provider_id,
                &setup.model,
                &pins,
                true,
            )?
        }
    };
    for w in &roles.warnings {
        eprintln!("[oah orchestrate] warning: {w}");
    }
    // Build each role's provider. Roles on the run's default
    // provider/model reuse the setup provider; any other pin goes
    // through the same builder as routing fallbacks, and a build
    // failure is a hard error naming the role.
    let mut role_providers: std::collections::HashMap<(String, String), Arc<dyn Provider>> =
        std::collections::HashMap::new();
    role_providers.insert(
        (setup.provider_id.clone(), setup.model.clone()),
        setup.provider.clone(),
    );
    let planner_provider = build_role_provider(
        &mut role_providers,
        "planner",
        &roles.planner,
        &args.script,
        cfg.api_key.as_deref(),
    )
    .await?;
    let executor_provider = build_role_provider(
        &mut role_providers,
        "executor",
        &roles.executor,
        &args.script,
        cfg.api_key.as_deref(),
    )
    .await?;
    let verifier_provider = build_role_provider(
        &mut role_providers,
        "verifier",
        &roles.verifier,
        &args.script,
        cfg.api_key.as_deref(),
    )
    .await?;
    let critic_provider = match &roles.critic {
        Some(rc) => Some(
            build_role_provider(
                &mut role_providers,
                "critic",
                rc,
                &args.script,
                cfg.api_key.as_deref(),
            )
            .await?,
        ),
        None => None,
    };

    // Phase plan.
    let ou = ui::out();
    if ou.rich {
        let mut rows: Vec<(String, String)> = vec![
            (
                "planner".to_string(),
                format!("{}/{}", roles.planner.provider, roles.planner.model),
            ),
            (
                "executor".to_string(),
                format!("{}/{}", roles.executor.provider, roles.executor.model),
            ),
            (
                "verifier".to_string(),
                format!("{}/{}", roles.verifier.provider, roles.verifier.model),
            ),
        ];
        if let Some(c) = &roles.critic {
            rows.push((
                "critic".to_string(),
                format!(
                    "{}/{} {}",
                    c.provider,
                    c.model,
                    ou.paint(
                        ui::Role::Faint,
                        "(reviews the build; a BLOCK stops the run)"
                    )
                ),
            ));
        }
        let mut body = ou.kv(&rows);
        body.push(phase_timeline(ou, None));
        println!(
            "\n{}",
            ou.panel(
                &format!("orchestrate · {}", ui::truncate(&task, 48)),
                &body,
                ui::Role::Accent
            )
        );
        for phase in [Phase::Spec, Phase::Plan, Phase::Build, Phase::Test, Phase::Review, Phase::Ship] {
            println!(
                "  {}",
                ou.paint(
                    ui::Role::Faint,
                    &format!(
                        "{:<6} tools: {}",
                        phase.as_str(),
                        ToolPolicy::allowed_tools(phase).join(", ")
                    )
                )
            );
        }
    } else {
        println!("\n[oah orchestrate] phase plan for: {task}");
        println!("  roles: planner {}/{} · executor {}/{} · verifier {}/{}",
            roles.planner.provider, roles.planner.model,
            roles.executor.provider, roles.executor.model,
            roles.verifier.provider, roles.verifier.model);
        if let Some(c) = &roles.critic {
            println!("  critic: {}/{} (reviews the build; a BLOCK stops the run)", c.provider, c.model);
        }
        for phase in [Phase::Spec, Phase::Plan, Phase::Build, Phase::Test, Phase::Review, Phase::Ship] {
            println!("  {:<6} tools: {}", phase.as_str(), ToolPolicy::allowed_tools(phase).join(", "));
        }
    }
    println!("\n{}", contract.to_markdown());

    let mut events = PrintEvents::new();

    // 3. Plan phase — planner agent, read-only tools.
    if ui::out().rich {
        println!("\n{}", phase_header(ui::out(), 0, "plan", " (read-only)"));
    } else {
        println!("[oah orchestrate] phase: plan (read-only)");
    }
    let planner = phase_agent(
        &setup,
        &run_args,
        phase_registry(&setup, Phase::Plan),
        Phase::Plan,
        "You are the Planner. Read the task and the build contract, inspect the workspace with read-only tools (read, grep, glob, ls), and produce the plan. Do not write or edit files and do not run commands.".to_string(),
        single_model,
        false,
        planner_provider,
        roles.planner.model.clone(),
    );
    let plan_outcome = planner
        .run(
            "orchestrate/plan",
            vec![Message::user_text(format!(
                "Plan this task.\n\nTASK:\n{task}\n\nBUILD CONTRACT:\n{}\n\nIf the work splits into independent tracks that different workers could do in parallel, end your reply with a swarm plan as a fenced ```json block of the form {{\"tracks\": [{{\"name\": \"...\", \"task\": \"...\", \"owned_files\": [\"...\"], \"done_criteria\": \"...\", \"blocked_by\": [\"names of tracks that must finish first\"], \"human_only\": false}}], \"verifiers\": N}} with roughly one verifier per 2-4 workers. Only declare blocked_by for true dependencies; a track that is itself a human-only procedure gets \"human_only\": true. Also surface your assumptions: end your reply with a fenced ```json block of the form {{\"assumptions\": [\"what you assumed rather than verified\"], \"open_questions\": [\"questions you could not settle\"]}} — an open question blocks the build, so list only questions that genuinely block.",
                contract.to_markdown()
            ))],
            None,
            &mut events,
        )
        .await?;
    print_outcome(&plan_outcome, events.streamed, setup.agent_config.cost_budget_usd, None);
    if plan_outcome.stop != open_agent_harness::agent::AgentStop::Completed {
        eprintln!("[oah orchestrate] plan phase did not complete (stop: {}); stopping before build", plan_outcome.stop.as_str());
        note_human_wait("plan", &plan_outcome);
        return Ok(2);
    }

    // 3a. Assumption-surfacing: the planner's assumptions are
    // printed with the plan (named, so a human can strike the
    // wrong ones), and open questions — from the contract or the
    // planner — BLOCK the Plan→Build gate like a missing
    // contract part. Building on an unsettled question is how
    // plans go wrong quietly.
    let notes = open_agent_harness::orchestrator::extract_plan_notes(&plan_outcome.final_text);
    let mut assumptions: Vec<String> = contract.assumptions.clone();
    assumptions.extend(notes.assumptions.iter().cloned());
    if !assumptions.is_empty() {
        println!("[oah orchestrate] planner assumptions (surfaced, not verified):");
        for a in &assumptions {
            println!("  - {a}");
        }
    }
    let mut open_questions: Vec<String> = contract.open_questions.clone();
    open_questions.extend(notes.open_questions.iter().cloned());
    if !open_questions.is_empty() {
        eprintln!("[oah orchestrate] OPEN QUESTIONS block the Plan→Build gate — settle them in the contract and re-run:");
        for q in &open_questions {
            eprintln!("  - {q}");
        }
        return Ok(2);
    }

    // 3b. Swarm plan resolution: an explicit --swarm file wins
    // (and must parse — a bad file is a hard error, not a silent
    // fallback); otherwise a valid plan in the planner's output is
    // adopted; otherwise the build stays a single executor run.
    let swarm_plan: Option<open_agent_harness::orchestrator::SwarmPlan> = match &args.swarm {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading swarm plan {}", path.display()))?;
            let plan: open_agent_harness::orchestrator::SwarmPlan =
                serde_json::from_str(&text)
                    .with_context(|| format!("parsing swarm plan {}", path.display()))?;
            plan.validate()
                .with_context(|| format!("validating swarm plan {}", path.display()))?;
            if let Some(w) = plan.ratio_warning() {
                eprintln!("[oah orchestrate] warning: {w}");
            }
            println!(
                "[oah orchestrate] swarm plan from {} — {} worker(s), {} verifier(s)",
                path.display(),
                plan.worker_count(),
                plan.verifier_count()
            );
            Some(plan)
        }
        None => match open_agent_harness::orchestrator::extract_swarm_plan(&plan_outcome.final_text) {
            Some(plan) => {
                if let Some(w) = plan.ratio_warning() {
                    eprintln!("[oah orchestrate] warning: {w}");
                }
                println!(
                    "[oah orchestrate] swarm plan from the planner's output — {} worker(s), {} verifier(s)",
                    plan.worker_count(),
                    plan.verifier_count()
                );
                Some(plan)
            }
            None => None,
        },
    };

    // 4. Build phase — one executor agent, or the swarm fan-out
    // when a swarm plan is in play. Either way the rest of the
    // flow consumes the same products: the build's text, its stop
    // label and step count, and (swarm only) the fan-out record.
    if ui::out().rich {
        println!("\n{}", phase_header(ui::out(), 1, "build", ""));
    } else {
        println!("[oah orchestrate] phase: build");
    }
    let tp = trace_path(&run_args)?;
    let mut swarm_build: Option<SwarmBuild> = None;
    // The build trace, kept so the final artifact bundle (after
    // review + scope) can be regenerated from it at the end.
    // Assigned by whichever build path runs (swarm or single
    // executor) — both branches assign it before any read.
    let build_trace_for_artifact: Option<Trace>;
    // Surgical scope (the surgical-changes principle, mechanized): the build's diff
    // partitioned against the declared ownership (contract +
    // swarm tracks). Filled in by whichever build path runs.
    let mut scope_report: Option<open_agent_harness::surgical::ScopeReport> = None;
    let (build_text, build_stop_label, build_steps) = if let Some(plan) = &swarm_plan {
        // Declared ownership is enforced on the build registry,
        // not just partitioned afterwards: workers writing outside
        // the contract + track ownership are refused in the tool
        // layer. No declared ownership = no enforcement (the
        // partition below then reports nothing either).
        let mut build_owned: Vec<String> =
            contract.ownership.iter().map(|(f, _)| f.clone()).collect();
        for t in &plan.tracks {
            build_owned.extend(t.owned_files.iter().cloned());
        }
        let build_registry = if build_owned.is_empty() {
            setup.registry.clone()
        } else {
            eprintln!(
                "[oah orchestrate] write scope enforced for the build: [{}]",
                build_owned.join(", ")
            );
            Arc::new(setup.registry.clone_with_scope(build_owned))
        };
        let mut swarm = run_swarm_build(
            &setup,
            &run_args,
            &roles,
            executor_provider.clone(),
            verifier_provider.clone(),
            plan,
            &contract,
            &task,
            single_model,
            &mut events,
            build_registry,
        )
        .await?;
        let build_cwd = run_args
            .cwd
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let mut owned: Vec<String> =
            contract.ownership.iter().map(|(f, _)| f.clone()).collect();
        for t in &plan.tracks {
            owned.extend(t.owned_files.iter().cloned());
        }
        if !owned.is_empty() {
            let changed = open_agent_harness::surgical::changed_files(&build_cwd);
            let report = open_agent_harness::surgical::partition(&changed, &owned);
            swarm.trace.meta["out_of_scope_files"] = json!(report.out_of_scope);
            swarm.trace.meta["in_scope_files"] = json!(report.in_scope);
            scope_report = Some(report);
        }
        std::fs::write(&tp, swarm.trace.to_json())?;
        eprintln!("[oah] trace (OpenAgentEval format): {}", tp.display());
        capture_lessons(&swarm.trace, None);
        capture_outcome(&swarm.trace, None);
        capture_artifact(&swarm.trace, None, Vec::new());
        if let Some(stop) = &swarm.stopped {
            eprintln!(
                "[oah orchestrate] swarm build stopped ({}): {}; stopping before test",
                stop.as_str(),
                swarm.stop_detail
            );
            if ui::out().rich {
                let ou = ui::out();
                let body = ou.kv(&[
                    (
                        "plan".to_string(),
                        format!(
                            "{} ({} steps)",
                            plan_outcome.stop.as_str(),
                            plan_outcome.steps
                        ),
                    ),
                    (
                        "build".to_string(),
                        format!(
                            "swarm stopped — {}{}",
                            swarm.stop_detail,
                            if swarm.budget_stop { " (budget stop)" } else { "" }
                        ),
                    ),
                    (
                        "result".to_string(),
                        ou.chip("NOT SHIPPED", ui::Role::Danger),
                    ),
                ]);
                println!("{}", ou.panel("phase report", &body, ui::Role::Danger));
            } else {
                println!("[oah orchestrate] phase report");
                println!("  plan:    {} ({} steps)", plan_outcome.stop.as_str(), plan_outcome.steps);
                println!(
                    "  build:   swarm stopped — {}{}",
                    swarm.stop_detail,
                    if swarm.budget_stop { " (budget stop)" } else { "" }
                );
                println!("  result:  NOT SHIPPED (build incomplete)");
            }
            return Ok(2);
        }
        let steps = swarm.total_steps;
        let text = swarm.combined_text.clone();
        build_trace_for_artifact = Some(swarm.trace.clone());
        swarm_build = Some(swarm);
        (text, "completed".to_string(), steps)
    } else {
        let contract_owned: Vec<String> =
            contract.ownership.iter().map(|(f, _)| f.clone()).collect();
        let executor_registry = if contract_owned.is_empty() {
            setup.registry.clone()
        } else {
            eprintln!(
                "[oah orchestrate] write scope enforced for the build: [{}]",
                contract_owned.join(", ")
            );
            Arc::new(setup.registry.clone_with_scope(contract_owned))
        };
        let mut executor = phase_agent(
            &setup,
            &run_args,
            executor_registry,
            Phase::Build,
            "You are the Executor. Carry out the build contract: implement the change, using write/edit/bash as needed. Own the files listed in the contract.".to_string(),
            single_model,
            true,
            executor_provider,
            roles.executor.model.clone(),
        );
        // A pinned critic reviews the executor's output at the end of
        // the build run; a BLOCK verdict stops the run (CriticBlocked)
        // before the test phase, like any blocking critic.
        if let (Some(rc), Some(cp)) = (&roles.critic, &critic_provider) {
            executor.critic = Some(CriticConfig {
                provider: cp.clone(),
                model: rc.model.clone(),
                blocking: true,
            });
        }
        let exec_outcome = executor
            .run(
                "orchestrate/build",
                vec![Message::user_text(format!(
                    "Execute the plan.\n\nTASK:\n{task}\n\nBUILD CONTRACT:\n{}\n\nPLAN:\n{}",
                    contract.to_markdown(),
                    plan_outcome.final_text
                ))],
                None,
                &mut events,
            )
            .await?;
        print_outcome(&exec_outcome, events.streamed, setup.agent_config.cost_budget_usd, None);
        let mut build_trace = exec_outcome.trace.clone();
        build_trace.meta["roles"] = roles_meta(&roles);
        let build_cwd = run_args
            .cwd
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        if let Some(report) = surgical_scope(&build_cwd, Some(&contract), &[]) {
            build_trace.meta["out_of_scope_files"] = json!(report.out_of_scope);
            build_trace.meta["in_scope_files"] = json!(report.in_scope);
            scope_report = Some(report);
        }
        std::fs::write(&tp, build_trace.to_json())?;
        eprintln!("[oah] trace (OpenAgentEval format): {}", tp.display());
        capture_lessons(&build_trace, None);
        capture_outcome(&build_trace, None);
        capture_artifact(&build_trace, None, Vec::new());
        build_trace_for_artifact = Some(build_trace);
        if exec_outcome.stop != open_agent_harness::agent::AgentStop::Completed {
            if !exec_outcome.human_only_blocks.is_empty() {
                match open_agent_harness::wizard::emit_handoff_wizard(
                    &exec_outcome.human_only_blocks,
                    &open_agent_harness::wizard::resume_command(),
                    &build_cwd,
                    "oah-wizard-orchestrate.sh",
                ) {
                    Ok(path) => eprintln!(
                        "[oah orchestrate] handoff wizard: {} — walk it to do the human stages, then resume",
                        path.display()
                    ),
                    Err(e) => eprintln!("[oah] warning: could not emit handoff wizard: {e}"),
                }
            }
            eprintln!("[oah orchestrate] build phase did not complete (stop: {}); stopping before test", exec_outcome.stop.as_str());
            note_human_wait("build", &exec_outcome);
            return Ok(2);
        }
        (
            exec_outcome.final_text.clone(),
            exec_outcome.stop.as_str().to_string(),
            exec_outcome.steps,
        )
    };

    // Swarm handoff wizard: tracks that ended human-blocked (a
    // declared human-only track, or a worker the gate stopped)
    // leave a procedure behind — emit the wizard for it.
    if let Some(swarm) = &swarm_build {
        let human_blocked: Vec<String> = swarm
            .trace
            .meta
            .get("frontier")
            .and_then(|f| f.get("human_blocked"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| format!("track '{s}' (see the frontier report)")))
                    .collect()
            })
            .unwrap_or_default();
        if !human_blocked.is_empty() {
            let dir = run_args
                .cwd
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            match open_agent_harness::wizard::emit_handoff_wizard(
                &human_blocked,
                &open_agent_harness::wizard::resume_command(),
                &dir,
                "oah-wizard-orchestrate.sh",
            ) {
                Ok(path) => eprintln!(
                    "[oah orchestrate] handoff wizard: {} — walk it to do the human stages, then resume",
                    path.display()
                ),
                Err(e) => eprintln!("[oah] warning: could not emit handoff wizard: {e}"),
            }
        }
    }

    // 5. Test phase — honest checks when configured. With no checks
    // configured there is no Test evidence: the gate blocks Ship
    // (add [[checks]] to oah.toml to pass it) — except in the
    // scripted-demo mode, where there is nothing real to verify.
    if ui::out().rich {
        println!("\n{}", phase_header(ui::out(), 2, "test", ""));
    } else {
        println!("[oah orchestrate] phase: test");
    }
    let cwd = run_args
        .cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let verify_passed = if cfg.checks.is_empty() {
        if setup.provider_id == "fake" {
            println!("[oah orchestrate] no [[checks]] configured — demo mode, nothing real to verify");
            true
        } else {
            println!("[oah orchestrate] no [[checks]] configured — Test evidence missing; the Ship gate will block. Add [[checks]] to oah.toml.");
            false
        }
    } else {
        let report = open_agent_harness::verify::verify(&cfg.checks, &cwd)?;
        for r in &report.results {
            println!("[{}] {} — {}", if r.passed { "pass" } else { "FAIL" }, r.name, r.reason);
        }
        report.passed
    };

    // 6. Review phase. Single build: the two-axis review
    // (Standards × Spec, fresh agents in parallel). Swarm build:
    // the swarm's verifier agents already
    // reviewed their assigned workers inside the build; their
    // verdicts aggregate here with the same rules (any BLOCK
    // blocks; all PASS passes; anything else is no verdict), and
    // a pinned critic, when set, adds one independent pass over
    // the combined swarm output.
    if ui::out().rich {
        println!("\n{}", phase_header(ui::out(), 3, "review", ""));
    } else {
        println!("[oah orchestrate] phase: review");
    }
    // The two-axis report, kept for the run's artifact bundle
    // (the swarm path's verdicts live in the build trace itself).
    let mut review_summary: Option<(
        open_agent_harness::artifacts::AxisSummary,
        open_agent_harness::artifacts::AxisSummary,
    )> = None;
    let (critic_passed, review_stop_label) = if let Some(swarm) = &swarm_build {
        let mut combined = if swarm.verdicts.iter().any(|v| *v == Some(false)) {
            Some(false)
        } else if !swarm.verdicts.is_empty()
            && swarm.verdicts.iter().all(|v| *v == Some(true))
        {
            Some(true)
        } else {
            None
        };
        println!(
            "[oah orchestrate] swarm verdicts: {:?} (aggregated: {:?})",
            swarm.verdicts, combined
        );
        if let (Some(rc), Some(cp)) = (&roles.critic, &critic_provider) {
            let critic = phase_agent(
                &setup,
                &run_args,
                phase_registry(&setup, Phase::Review),
                Phase::Review,
                "You are the Critic, a fresh reviewer who did not write this code. Read the swarm's combined output, check it against the build contract's proof, and end with exactly one line: 'VERDICT: PASS' or 'VERDICT: BLOCK' with the reason. Read-only tools only.".to_string(),
                single_model,
                false,
                cp.clone(),
                rc.model.clone(),
            );
            let out = critic
                .run(
                    "orchestrate/review",
                    vec![Message::user_text(format!(
                        "Review the swarm's combined work.\n\nTASK:\n{task}\n\nBUILD CONTRACT:\n{}\n\nSWARM RESULT:\n{}",
                        contract.to_markdown(),
                        build_text
                    ))],
                    None,
                    &mut events,
                )
                .await?;
            print_outcome(&out, events.streamed, setup.agent_config.cost_budget_usd, None);
            match verdict_of(&out) {
                Some(false) => combined = Some(false),
                // A critic that ran but returned no verdict leaves
                // the review evidence incomplete.
                None => {
                    if combined == Some(true) {
                        combined = None;
                    }
                }
                Some(true) => {}
            }
            println!("[oah orchestrate] pinned critic verdict: {:?}", verdict_of(&out));
        }
        (combined, "swarm".to_string())
    } else {
        // Two-axis review: Standards and Spec axes, two fresh
        // agents in parallel on the verifier role's provider.
        // critic_passed is Some(true) only when BOTH axes ran
        // and passed — the axes are never merged into one score.
        let report = run_two_axis_review(
            &setup,
            &run_args,
            verifier_provider.clone(),
            roles.verifier.model.clone(),
            single_model,
            &cwd,
            Some(&contract),
            &build_text,
        )
        .await;
        review_summary = Some((
            open_agent_harness::artifacts::AxisSummary {
                verdict: report.standards.verdict.label(),
                findings: report.standards.findings.clone(),
            },
            open_agent_harness::artifacts::AxisSummary {
                verdict: report.spec.verdict.label(),
                findings: report.spec.findings.clone(),
            },
        ));
        (report.critic_passed(), "two-axis".to_string())
    };

    // 7. Checkpoint before compaction / handoff.
    let checkpoint = Checkpoint {
        goal: task.clone(),
        owned_paths: contract
            .ownership
            .iter()
            .map(|(f, _)| f.clone())
            .collect(),
        interfaces: contract.inputs.clone(),
        test_results: vec![format!(
            "verify: {}",
            if verify_passed { "pass" } else { "FAIL" }
        )],
        next_action: if critic_passed == Some(true) {
            "Ship: phase gates pass.".to_string()
        } else {
            "Do not ship: fix the verifier's findings and re-run.".to_string()
        },
    };
    println!("[oah orchestrate] checkpoint (written before compaction):\n{}", checkpoint.to_json()?);

    // 8. Phase report: walk the gates with the collected evidence.
    let evidence = PhaseEvidence { verify_passed, critic_passed };
    let ou = ui::out();
    let rich = ou.rich;
    if rich {
        let mut rows: Vec<(String, String)> = vec![
            (
                "plan".to_string(),
                format!(
                    "{} ({} steps)",
                    plan_outcome.stop.as_str(),
                    plan_outcome.steps
                ),
            ),
            (
                "build".to_string(),
                format!("{} ({} steps)", build_stop_label, build_steps),
            ),
            (
                "test".to_string(),
                if verify_passed {
                    ou.chip("checks pass", ui::Role::Success)
                } else {
                    ou.chip("checks fail", ui::Role::Danger)
                },
            ),
        ];
        match &scope_report {
            Some(scope) => rows.push(("scope".to_string(), scope.summary())),
            None => rows.push((
                "scope".to_string(),
                ou.paint(ui::Role::Faint, "not measured (no ownership declared)"),
            )),
        }
        rows.push((
            "review".to_string(),
            format!("{} (critic_passed={:?})", review_stop_label, critic_passed),
        ));
        let mut body = ou.kv(&rows);
        if let Some(scope) = &scope_report {
            for f in &scope.out_of_scope {
                body.push(format!(
                    "{} {}",
                    ou.paint(ui::Role::Danger, "out-of-scope:"),
                    ou.paint(ui::Role::Danger, f)
                ));
            }
        }
        body.push(phase_timeline(ou, Some(4)));
        println!("\n{}", ou.panel("phase report", &body, ui::Role::Accent));
    } else {
        println!("\n[oah orchestrate] phase report");
        println!("  plan:    {} ({} steps)", plan_outcome.stop.as_str(), plan_outcome.steps);
        println!("  build:   {} ({} steps)", build_stop_label, build_steps);
        println!("  test:    verify_passed={verify_passed}");
        match &scope_report {
            Some(scope) => {
                println!("  scope:   {}", scope.summary());
                for f in &scope.out_of_scope {
                    println!("           out-of-scope: {f}");
                }
            }
            None => println!("  scope:   not measured (no ownership declared)"),
        }
        println!("  review:  {} (critic_passed={:?})", review_stop_label, critic_passed);
    }
    let mut current = Phase::Spec;
    let mut shipped = false;
    for next in [Phase::Plan, Phase::Build, Phase::Test, Phase::Review, Phase::Ship] {
        match can_advance(current, next, &evidence) {
            Ok(()) => {
                if rich {
                    println!(
                        "  {} gate {current} {} {next}: {}",
                        ou.mark(ui::Glyph::Check, ui::Role::Success),
                        ou.glyph(ui::Glyph::Arrow),
                        ou.chip("pass", ui::Role::Success)
                    );
                } else {
                    println!("  gate {current} -> {next}: pass");
                }
                current = next;
                if next == Phase::Ship {
                    shipped = true;
                }
            }
            Err(e) => {
                if rich {
                    println!(
                        "  {} gate {current} {} {next}: {} — {e}",
                        ou.mark(ui::Glyph::Cross, ui::Role::Danger),
                        ou.glyph(ui::Glyph::Arrow),
                        ou.chip("BLOCKED", ui::Role::Danger)
                    );
                } else {
                    println!("  gate {current} -> {next}: BLOCKED — {e}");
                }
                break;
            }
        }
    }
    // The orchestration's artifact bundle: regenerate the build
    // trace's bundle now that review and scope evidence exists,
    // so the bundle tells the whole run's story (same trace id,
    // same bundle dir — the richer report replaces the build's).
    if let Some(trace) = &build_trace_for_artifact {
        capture_artifact(
            trace,
            review_summary,
            scope_report
                .as_ref()
                .map(|s| s.incidental.clone())
                .unwrap_or_default(),
        );
    }
    if shipped {
        if rich {
            println!(
                "{}",
                ou.panel(
                    "verdict",
                    &[format!(
                        "{} {}",
                        ou.mark(ui::Glyph::Check, ui::Role::Success),
                        ou.paint(ui::Role::Bold, "SHIP — all phase gates pass")
                    )],
                    ui::Role::Success
                )
            );
        } else {
            println!("[oah orchestrate] SHIP: all phase gates pass");
        }
        Ok(0)
    } else {
        if rich {
            eprintln!(
                "{}",
                ou.panel(
                    "verdict",
                    &[format!(
                        "{} {}",
                        ou.mark(ui::Glyph::Cross, ui::Role::Danger),
                        ou.paint(
                            ui::Role::Bold,
                            "NOT SHIPPED — a phase gate blocked the run"
                        )
                    )],
                    ui::Role::Danger
                )
            );
        } else {
            eprintln!("[oah orchestrate] NOT SHIPPED: a phase gate blocked the run");
        }
        Ok(2)
    }
}

// ---------------- init ----------------

const INIT_TEMPLATE: &str = r#"# oah.toml — created by `oah init` (OpenAgentHarness).
#
# Out of the box this runs the built-in demo: the scripted fake
# provider, no model skill, no account, no key. `oah run "task"`
# works on a fresh clone.
# To use a real model (Layer 1), set provider/model to a catalogue
# entry (see `oah models`) and configure its key (`oah auth login`,
# or the provider's API-key env var). Example:
#   provider = "anthropic"
#   model = "claude-sonnet-4-5"

provider = "fake"
model = "fake-1"

# Budgets: the loop stops before the next tool runs when either is exceeded.
max_steps = 50
# Degenerate-output breaker: stop when the same tool call returns
# identical output this many times in a row (default 3; 0 disables).
# max_same_output = 3
token_budget = 100000
# cost_budget_usd = 5.0

# Human-only actions: the agent must never do these alone. This is the
# default list; add entries with human_only_extra, or replace it here.
human_only = [
  "git push",
  "git merge",
  "git reset --hard",
  "rm -rf",
  "rm -r /",
  "kubectl delete",
  "terraform destroy",
  "aws s3 rm",
  "drop table",
  "shutdown",
  "reboot",
  "mkfs",
  "dd if=",
]

# Skills: discovered from ./.oah/skills/, ./skills/, and
# ~/.config/oah/skills/ (one directory per skill, each with a
# SKILL.md). The agent sees names + one-line descriptions and loads
# full bodies on demand with the `skill` tool.
# [skills]
# enabled = true
# allowlist = ["release-check"]

# Model routing (failure-triggered, not cost-based): after
# escalate_after_failures consecutive provider errors — or when the
# critic rejects the run's work — the loop switches to the fallback
# model for the rest of the run and records the switch. In `oah
# chat`, /model <provider>:<model> switches manually.
# [models]
# primary = "anthropic:claude-sonnet-4-5"
# fallback = "openai:gpt-5"
# escalate_after_failures = 2
#
# Auto-decision (model router): mode = "router" makes the harness
# classify each task (code / reasoning / quick / long-context /
# general) and pick a model from the candidate pool itself —
# capability tier first, then known price; unknown prices are
# never treated as free, and every pick is recorded in the session
# and the trace. `oah route "<task>"` shows a pick without running
# anything. The budget caps the estimated cost per task when a
# cheaper known-price candidate fits the class.
# mode = "router"
# candidates = ["anthropic:claude-sonnet-4-5", "anthropic:claude-haiku-4-5", "openai:gpt-5-mini"]
# router_budget_per_task = 0.05

# Agent teams: named agents that run concurrently inside a session,
# with mailboxes (note / ask / follow-up / stop), a shared blackboard
# (the `context` tool), and a task board. The lead drives them with
# the `team` tool; in `oah chat`, /agents, /focus <name>, /ask,
# /board and /teamstop work with the team directly. Off by default.
# [team]
# enabled = true
# max_agents = 8
# default_agent_budget_tokens = 50000
# worktrees = true   # per-agent git worktree isolation (default on in a git repo)

# Lean runs (docs/LEAN.md): a smaller surface for strong models.
# [prompt]
# profile = "auto"      # "auto" (default) | "standard" | "lean"
#                       # auto is tier-aware: frontier-tier models
#                       # get the lean ~200-word prompt (and
#                       # model-managed context), every other or
#                       # unknown model the assembled standard one.
#                       # --lean / --standard override per run.
# [tools]
# mode = "bash-only"    # "all" (default) | "bash-only" — the
#                       # shell is the only tool offered; the
#                       # gate, sandbox and budgets are unchanged;
#                       # --bash-only does the same
# [context]
# scratchpad = true     # a working-context file beside the
#                       # session file, kept by the agent itself
#                       # and re-sent every step; --scratchpad too
# tool_index = true     # index every tool result beside the
#                       # session and offer search_outputs, so the
#                       # agent can find earlier outputs instead
#                       # of re-running commands; --tool-index too.
#                       # (`oah auto` attaches it by default; set
#                       # false here to keep auto runs unindexed.)
# self_manage = true    # model-managed context: a per-step
#                       # context meter in the prompt plus the
#                       # prune_context tool, so the model drops
#                       # stale tool output itself; threshold
#                       # compaction stays as the backstop;
#                       # --self-manage does the same

# Loop defaults for `oah loop` (run-check-act cycles): the most
# cycles a loop may run before stopping. The --max-cycles flag
# overrides this; the built-in default is 10.
# [loop]
# max_cycles = 10

# Autonomous mode caps for `oah auto` (the run-until-done
# driver): rounds of plan/build/verify, failed attempts per
# track before the track escalates to the human, and the
# wall-clock cap per invocation. The --max-rounds /
# --max-attempts / --max-wall-secs flags override these; the
# built-in defaults are 8 / 3 / 3600.
# [auto]
# max_rounds = 8
# max_track_attempts = 3
# max_wall_secs = 3600

# Lifecycle hooks: shell commands fired on loop events (run_started,
# run_finished, pre_tool, post_tool, pre_compaction, budget_warning,
# budget_stopped, eval_finished, model_switched, skill_loaded,
# human_wait, tool_calls_refused, degenerate_output_breaker). The
# event arrives as JSON on stdin; stdout is captured into the trace.
# A failing or slow hook never crashes the run — except a pre_tool
# hook exiting with code 2, which denies that tool call.
# [[hooks]]
# event = "pre_tool"
# command = "./scripts/guard.sh"
# timeout_secs = 5

# MCP servers: connected at startup; their tools join the
# built-ins through the same gate and budgets. One entry per
# server — a stdio server (command + args) or an HTTP server
# (url, plus bearer_env naming the env var that holds the token).
# [[mcp.servers]]
# name = "filesystem"
# command = "npx"
# args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/allowed/dir"]
#
# Servers configured for other tools on this machine (Claude
# Code, Cursor, Codex, this project's .mcp.json) are ALSO picked
# up automatically at startup, in memory only — nothing is
# written to this file. `oah discover` shows what is found;
# `oah discover --import` appends them here permanently. To turn
# the automatic pickup off:
# [mcp]
# auto_discover = false
"#;

fn cmd_init() -> Result<()> {
    let path = PathBuf::from("oah.toml");
    if path.exists() {
        return Err(anyhow!(
            "oah.toml already exists in the current directory — refusing to overwrite it. Edit it directly to change the configuration."
        ));
    }
    std::fs::write(&path, INIT_TEMPLATE)?;
    println!("wrote oah.toml — default model is the built-in demo (fake provider, no key needed).");
    println!("Run `oah run \"your task\"` to try it, or edit oah.toml to point at a real model.");
    Ok(())
}

fn static_source(provider: &str, store: &CredentialStore) -> Source {
    let spec = spec::spec(provider);
    if let Some(s) = spec {
        for env_name in s.api_key_envs {
            if std::env::var(env_name).map(|v| !v.is_empty()).unwrap_or(false) {
                return Source::Env(env_name.to_string());
            }
        }
    }
    if store.get(provider).is_some() {
        return Source::Store;
    }
    match provider {
        "bedrock" => {
            if std::env::var("AWS_ACCESS_KEY_ID").is_ok()
                || dirs::home_dir().map(|h| h.join(".aws/credentials").exists()).unwrap_or(false)
            {
                return Source::AwsChain;
            }
        }
        "azure" => {
            if std::env::var("AZURE_CLIENT_ID").is_ok() {
                return Source::AzureEntra;
            }
        }
        "gemini" => {
            if open_agent_harness::cloud::adc_exists() {
                return Source::GoogleAdc;
            }
        }
        "ollama" => return Source::None,
        _ => {}
    }
    Source::None
}

async fn cmd_auth(action: AuthAction) -> Result<()> {
    match action {
        AuthAction::Status { provider } => {
            let store = CredentialStore::load()?;
            let ids: Vec<String> = match &provider {
                Some(p) => vec![p.clone()],
                None => spec::PROVIDERS.iter().map(|s| s.id.to_string()).collect(),
            };
            for id in ids {
                let src = static_source(&id, &store);
                let label = if src == Source::None && id != "ollama" {
                    "not configured"
                } else {
                    "ready"
                };
                println!("{id:<18} {label:<15} via {src}");
            }
            Ok(())
        }
        AuthAction::List => {
            let store = CredentialStore::load()?;
            if store.providers.is_empty() {
                println!("no stored credentials (env vars and cloud chains still apply)");
            }
            for (id, cred) in &store.providers {
                let kind = match cred {
                    StoredCredential::ApiKey { .. } => "api key",
                    StoredCredential::OAuth { .. } => "oauth",
                    StoredCredential::Aws { .. } => "aws keys",
                };
                println!("{id:<18} {kind}");
            }
            Ok(())
        }
        AuthAction::Logout { provider } => {
            let mut store = CredentialStore::load()?;
            if store.remove(&provider) {
                store.save()?;
                println!("removed stored credential for {provider}");
            } else {
                println!("no stored credential for {provider}");
            }
            Ok(())
        }
        AuthAction::SetKey { provider, from_env } => {
            let key = if let Some(var) = from_env {
                std::env::var(&var).with_context(|| format!("env var {var} is not set"))?
            } else {
                eprint!("Paste the API key for {provider} (input is not echoed to any log; it may be visible on your terminal): ");
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                line.trim().to_string()
            };
            if key.is_empty() {
                return Err(anyhow!("empty key"));
            }
            let mut store = CredentialStore::load()?;
            store.set(&provider, StoredCredential::ApiKey { key });
            store.save()?;
            println!("stored API key for {provider} in {}", auth::store_path()?.display());
            Ok(())
        }
        AuthAction::Login { provider, code } => cmd_login(&provider, code).await,
    }
}

async fn cmd_login(provider: &str, code_arg: Option<String>) -> Result<()> {
    // Google uses the user's own OAuth client.
    let oauth = if provider == "gemini" || provider == "google" {
        let cid = std::env::var("OAH_GOOGLE_CLIENT_ID").map_err(|_| {
            anyhow!(
                "Google OAuth needs your own OAuth client: set OAH_GOOGLE_CLIENT_ID and OAH_GOOGLE_CLIENT_SECRET (create a Desktop app client in Google Cloud Console), or use an API key / ADC instead (see docs/AUTH.md)"
            )
        })?;
        let secret = std::env::var("OAH_GOOGLE_CLIENT_SECRET")?;
        Some(auth::google_oauth_config(cid, secret))
    } else {
        auth::oauth_config(provider)
    };
    let cfg = match oauth {
        Some(c) => c,
        None => {
            // API-key providers: login == set-key.
            println!("{provider} uses an API key, not OAuth.");
            return Box::pin(cmd_auth(AuthAction::SetKey {
                provider: provider.to_string(),
                from_env: None,
            }))
            .await;
        }
    };
    let (verifier, challenge) = auth::pkce_pair();
    let state = uuid::Uuid::new_v4().simple().to_string();
    let url = auth::build_authorize_url(&cfg, &challenge, &state);
    println!("Open this URL in your browser and approve access:\n\n{url}\n");
    let raw_code = if let Some(c) = code_arg {
        c
    } else {
        eprint!("Paste the authorization code (or the full redirect URL) here: ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line
    };
    // Both the paste prompt and `--code` accept the combined
    // `code#state` form Anthropic's callback page shows; split it
    // the same way on either path (the `--code` value used to go to
    // the exchange verbatim, `#state` and all).
    let (code, pasted_state) = extract_code(raw_code.trim());
    if code.is_empty() {
        return Err(anyhow!("no code provided"));
    }
    let exchange_state = resolve_exchange_state(&state, pasted_state.as_deref())?;
    let client = open_agent_harness::http::client();
    let tokens = auth::exchange_code(&client, &cfg, &code, Some(&exchange_state), &verifier)
        .await
        .map_err(|e| anyhow!("OAuth login failed:\n{}", auth::error_chain(&e)))?;
    let mut stored = tokens.clone().into_stored();
    // Codex: pull the account id out of the id_token claims if present.
    if let (Some(id_token), StoredCredential::OAuth { account_id, .. }) =
        (&tokens.id_token, &mut stored)
    {
        if let Some(acc) = account_id_from_id_token(id_token) {
            *account_id = Some(acc);
        }
    }
    let store_provider = if provider == "google" { "gemini" } else { provider };
    let mut store = CredentialStore::load()?;
    store.set(store_provider, stored);
    store.save()?;
    println!(
        "logged in: stored OAuth tokens for {store_provider} in {}",
        auth::store_path()?.display()
    );
    Ok(())
}

/// Split a pasted login value into its authorization code and,
/// when present, the `state` that came back with it. Accepts the
/// combined `code#state` string Anthropic's callback page shows, a
/// full redirect URL (`?code=…&state=…`), or a bare code. The state
/// half is not decoration: Anthropic's token endpoint requires it
/// echoed in the exchange, so it must survive extraction.
fn extract_code(pasted: &str) -> (String, Option<String>) {
    fn param_value(haystack: &str, key: &str) -> Option<String> {
        let start = haystack.find(key)? + key.len();
        let rest = &haystack[start..];
        let end = rest
            .find(|c| c == '&' || c == '#' || c == ' ' || c == '\n' || c == '\r')
            .unwrap_or(rest.len());
        let value = &rest[..end];
        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    }
    fn fragment(pasted: &str) -> Option<String> {
        let rest = &pasted[pasted.find('#')? + 1..];
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let value = rest[..end].trim();
        if value.is_empty() {
            None
        } else {
            Some(value.to_string())
        }
    }
    if pasted.contains("code=") {
        let code = param_value(pasted, "code=").unwrap_or_default();
        let state = param_value(pasted, "state=").or_else(|| fragment(pasted));
        return (code, state);
    }
    if let Some(idx) = pasted.find('#') {
        return (pasted[..idx].to_string(), fragment(pasted));
    }
    (pasted.to_string(), None)
}

/// Decide which state goes to the token exchange. A state pasted
/// back with the code must be the one this login attempt generated;
/// a mismatch means the code came from an earlier attempt's browser
/// page and the exchange would only fail at the server — reject it
/// here, with the reason, before any request is made. A bare code
/// (no pasted state) falls back to the generated state, which is
/// what the authorize URL carried.
fn resolve_exchange_state(generated: &str, pasted: Option<&str>) -> Result<String> {
    match pasted {
        None => Ok(generated.to_string()),
        Some(s) if s == generated => Ok(generated.to_string()),
        Some(_) => Err(anyhow!(
            "the pasted code belongs to a different login attempt — run the login again and paste the fresh code from the new browser page"
        )),
    }
}

fn account_id_from_id_token(id_token: &str) -> Option<String> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let payload = URL_SAFE_NO_PAD.decode(parts[1]).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&payload).ok()?;
    v.get("https://api.openai.com/auth")
        .and_then(|a| a.get("chatgpt_account_id"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_string())
}

fn cmd_doctor() -> Result<()> {
    let u0 = ui::out();
    if !u0.rich {
        // The version line prints first, before any fallible
        // load — exactly as it always has.
        println!("oah {}", env!("CARGO_PKG_VERSION"));
    }
    let cfg = open_agent_harness::config::load()?;
    let config_line = match &cfg.loaded_from {
        Some(p) => format!("{}", p.display()),
        None => "none found (using defaults)".to_string(),
    };
    let config_found = cfg.loaded_from.is_some();
    let store_line = match auth::store_path() {
        Ok(p) => format!(
            "{} ({})",
            p.display(),
            if p.exists() { "exists" } else { "not created yet" }
        ),
        Err(e) => format!("error: {e}"),
    };
    let store_ok = auth::store_path().map(|p| p.exists()).unwrap_or(false);
    let git_line = match std::process::Command::new("git").arg("--version").output() {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Err(_) => "NOT FOUND (needed for the revert test)".to_string(),
    };
    let git_ok = !git_line.starts_with("NOT FOUND");
    let store = CredentialStore::load()?;
    let ready = spec::PROVIDERS
        .iter()
        .filter(|s| static_source(s.id, &store) != Source::None || s.id == "ollama")
        .count();
    // Outcome ledger (read-only aggregate; see docs/ORCHESTRATOR.md,
    // "Outcome-fed routing").
    let outcome_models =
        open_agent_harness::outcomes::OutcomeBook::load_default().models_with_records();
    // Ecosystem discovery (read-only scan; see docs/DISCOVERY.md).
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let instructions = discover::load_instructions(&cwd);
    let ecosystem = dirs::home_dir().map(|home| {
        let report = discover::scan(&home, &cwd);
        let user_skills = open_agent_harness::auth::config_dir()
            .map(|d| d.join("skills"))
            .ok();
        let n_skills =
            SkillCatalog::discover_all(&cwd, user_skills.as_deref(), Some(&home))
                .skills
                .len();
        (report.servers.len(), n_skills)
    });

    let u = ui::out();
    if u.rich {
        let ok = u.mark(ui::Glyph::Check, ui::Role::Success);
        let warn = u.mark(ui::Glyph::Warn, ui::Role::Warn);
        let bad = u.mark(ui::Glyph::Cross, ui::Role::Danger);
        let mut rows: Vec<(String, String)> = vec![
            (
                "config".to_string(),
                format!("{} {config_line}", if config_found { &ok } else { &warn }),
            ),
            (
                "credentials".to_string(),
                format!("{} {store_line}", if store_ok { &ok } else { &warn }),
            ),
            (
                "git".to_string(),
                format!("{} {git_line}", if git_ok { &ok } else { &bad }),
            ),
            (
                "providers".to_string(),
                format!(
                    "{} of {} with a credential source {}",
                    ready,
                    spec::PROVIDERS.len(),
                    u.paint(
                        ui::Role::Faint,
                        "(`oah auth status` for the breakdown)"
                    )
                ),
            ),
        ];
        match &instructions {
            Some(f) => rows.push((
                "instructions".to_string(),
                format!("{} {} ({})", ok, f.name, f.path.display()),
            )),
            None => rows.push((
                "instructions".to_string(),
                format!(
                    "{} none (no AGENTS.md, CLAUDE.md, or GEMINI.md in {})",
                    warn,
                    cwd.display()
                ),
            )),
        }
        if let Some((n_mcp, n_skills)) = ecosystem {
            rows.push((
                "ecosystem".to_string(),
                format!(
                    "{n_mcp} MCP server(s) in other tools' configs · {n_skills} skill(s) across all roots {}",
                    u.paint(ui::Role::Faint, "(`oah discover` for the full report)")
                ),
            ));
        }
        rows.push((
            "outcomes".to_string(),
            format!(
                "{outcome_models} model(s) with recorded track records {}",
                u.paint(ui::Role::Faint, "(`oah models` for the table)")
            ),
        ));
        let body = u.kv(&rows);
        println!(
            "{}",
            u.panel(
                &format!("oah doctor · v{}", env!("CARGO_PKG_VERSION")),
                &body,
                ui::Role::Accent
            )
        );
        return Ok(());
    }

    println!("config: {config_line}");
    println!("credential store: {store_line}");
    println!("git: {git_line}");
    println!("providers with a credential source: {ready} of {}", spec::PROVIDERS.len());
    println!("run `oah auth status` for the per-provider breakdown");
    match &instructions {
        Some(f) => println!("instructions: {} ({})", f.name, f.path.display()),
        None => println!(
            "instructions: none (no AGENTS.md, CLAUDE.md, or GEMINI.md in {})",
            cwd.display()
        ),
    }
    if let Some((n_mcp, n_skills)) = ecosystem {
        println!(
            "ecosystem: {} MCP server(s) in other tools' configs, {} skill(s) across all roots — `oah discover` for the full report",
            n_mcp,
            n_skills
        );
    }
    println!("model track records: {outcome_models} model(s) with recorded outcomes");
    Ok(())
}

fn cmd_models(provider: Option<String>) -> Result<()> {
    let store = CredentialStore::load()?;
    for s in spec::PROVIDERS {
        if let Some(p) = &provider {
            if s.id != p {
                continue;
            }
        }
        let src = static_source(s.id, &store);
        println!(
            "{:<18} {:<28} family: {:<10} auth: {}",
            s.id,
            s.display,
            s.family,
            if s.id == "ollama" {
                "not required".to_string()
            } else if src == Source::None {
                "not configured".to_string()
            } else {
                format!("via {src}")
            }
        );
        for m in s.models {
            let price = open_agent_harness::pricing::price_for(s.id, m);
            let price_s = match price {
                Some(p) if p.free_tier => "free tier ($0 within allowance)".to_string(),
                Some(p) => format!("${}/{} per 1M in/out", p.input_per_m, p.output_per_m),
                None => "price unknown".to_string(),
            };
            println!("    - {m}  ({price_s})");
        }
        if s.oauth {
            println!("    OAuth login available: oah auth login {}", s.id);
        }
    }
    // Track record: the outcome ledger's per-(model, class)
    // aggregates — the evidence outcome-fed routing ranks on.
    // Shown only when the ledger has anything in it.
    let book = open_agent_harness::outcomes::OutcomeBook::load_default();
    if !book.is_empty() {
        let rows: Vec<&open_agent_harness::outcomes::ClassStats> = book
            .class_rows()
            .iter()
            .filter(|r| provider.as_deref().map(|p| p == r.provider.as_str()).unwrap_or(true))
            .collect();
        if !rows.is_empty() {
            let rate = |r: &open_agent_harness::outcomes::ClassStats| {
                r.success_rate().map(|x| format!("{x:.2}")).unwrap_or_else(|| "n/a".to_string())
            };
            let u = ui::out();
            println!();
            if u.rich {
                let table_rows: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| {
                        vec![
                            format!("{}/{}", r.provider, r.model),
                            r.task_class.clone(),
                            r.runs.to_string(),
                            r.strong_successes.to_string(),
                            r.strong_failures.to_string(),
                            r.provider_error_switches.to_string(),
                            rate(r),
                        ]
                    })
                    .collect();
                println!("{}", u.rule(Some("track record (outcome ledger)")));
                println!(
                    "{}",
                    u.table(
                        &["model", "class", "runs", "strong pass", "strong fail", "switches", "rate"],
                        &table_rows
                    )
                );
            } else {
                println!("track record (outcome ledger):");
                for r in rows {
                    println!(
                        "    {}/{} [{}]: {} runs · {} strong successes · {} strong failures · {} provider-error switches · success rate {}",
                        r.provider,
                        r.model,
                        r.task_class,
                        r.runs,
                        r.strong_successes,
                        r.strong_failures,
                        r.provider_error_switches,
                        rate(r)
                    );
                }
            }
        }
    }
    Ok(())
}

/// Record a finished run in the knowledge graph and append a memory
/// record for the next run to recall (design doc §9, paper §4).
/// Best-effort: graph/memory failures are warnings, never run failures.
fn record_run_in_graph_and_memory(trace: &Trace, session_path: &std::path::Path) {
    let (nodes, edges) = extract_from_trace(trace);
    let mut graph = match Graph::open() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("[oah] warning: could not open knowledge graph: {e}");
            return;
        }
    };
    for node in nodes {
        let _ = graph.add_node(node);
    }
    for edge in edges {
        let _ = graph.add_edge(edge);
    }
    // Files touched + failure signature, from the trace spans.
    let mut files: Vec<String> = Vec::new();
    let mut failure_signature: Option<String> = None;
    fn walk(
        spans: &[open_agent_harness::trace::Span],
        files: &mut Vec<String>,
        sig: &mut Option<String>,
    ) {
        for s in spans {
            if s.kind == "tool" && matches!(s.name.as_str(), "read" | "write" | "edit") {
                if let Some(p) = s.inputs.get("path").and_then(|v| v.as_str()) {
                    if !files.contains(&p.to_string()) {
                        files.push(p.to_string());
                    }
                }
            }
            if sig.is_none() {
                if let Some(err) = &s.error {
                    *sig = Some(err.lines().next().unwrap_or("").to_string());
                }
            }
            walk(&s.children, files, sig);
        }
    }
    walk(&trace.spans, &mut files, &mut failure_signature);
    // Memory write-back (paper invariant 2: every Memory derived
    // from a Run). Summary is the final text truncated to 500 chars.
    let final_text = trace.final_output.as_str().unwrap_or("").to_string();
    let summary: String = final_text.chars().take(500).collect();
    let mut record = MemoryRecord::new(
        session_path.to_string_lossy(),
        trace.trace_id.clone(),
        summary.clone(),
    );
    record.verdict = Some(trace.status.clone());
    record.files = files.clone();
    record.failure_signature = failure_signature;
    match MemoryStore::open() {
        Ok(mut store) => {
            if let Err(e) = store.append(record.clone()) {
                eprintln!("[oah] warning: could not append memory: {e}");
            }
        }
        Err(e) => eprintln!("[oah] warning: could not open memory store: {e}"),
    }
    let memory_id = format!("memory:{}", record.id);
    let _ = graph.add_node(
        Node::new(&memory_id, NodeType::Memory, &record.summary).with_attrs(json!({
            "summary": record.summary,
            "files": record.files,
            "failure_signature": record.failure_signature,
        })),
    );
    let _ = graph.add_edge(Edge::new(
        &memory_id,
        format!("run:{}", trace.trace_id),
        EdgeType::DerivedFrom,
    ));
    let violations = graph.verify_invariants();
    if !violations.is_empty() {
        // Cap the dump: most violations are pre-existing graph
        // debt from older runs, and printing all of them after
        // every run buries the run's own outcome. The full list
        // stays one explicit command away (`oah graph check`).
        eprintln!(
            "[oah] graph invariants: {} violation(s) in the accumulated graph",
            violations.len()
        );
        for v in violations.iter().take(3) {
            eprintln!("  VIOLATION: {v}");
        }
        if violations.len() > 3 {
            eprintln!(
                "  … and {} more — run `oah graph check` for the full list",
                violations.len() - 3
            );
        }
    }
}

/// Record a verify run's checks in the graph as Check nodes, so the
/// run's Verdict is justified by recorded checks (paper invariant 1).
/// Subjects of human-only actions the gate denied anywhere in a
/// trace (the registry's denial text rides in span errors), in
/// first-attempt order, deduplicated. The frontier engine uses
/// this to mark a swarm track human-blocked: it surfaces in the
/// frontier report and is never retried around the gate.
fn human_only_blocks_in_trace(trace: &Trace) -> Vec<String> {
    fn scan(text: &str, out: &mut Vec<String>) {
        let marker = "human-only action blocked: '";
        let mut rest = text;
        while let Some(start) = rest.find(marker) {
            let after = &rest[start + marker.len()..];
            let Some(end) = after.find('\'') else { break };
            let subject = after[..end].to_string();
            if !out.contains(&subject) {
                out.push(subject);
            }
            rest = &after[end..];
        }
    }
    fn walk(span: &Span, out: &mut Vec<String>) {
        if let Some(e) = &span.error {
            scan(e, out);
        }
        if let Value::String(s) = &span.outputs {
            scan(s, out);
        }
        for child in &span.children {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    for span in &trace.spans {
        walk(span, &mut out);
    }
    out
}

fn record_verify_in_graph(results: &[open_agent_harness::verify::CheckResult], label: &str) {
    record_verify_in_graph_scoped(results, label, None);
}

/// As `record_verify_in_graph`, plus the surgical scope outcome
/// in the trace meta (`out_of_scope_files`) so the lessons loop
/// can derive `scope_violation` candidates from it.
fn record_verify_in_graph_scoped(
    results: &[open_agent_harness::verify::CheckResult],
    label: &str,
    scope: Option<&open_agent_harness::surgical::ScopeReport>,
) {
    let mut builder = TraceBuilder::new(label, "oah-verify");
    for r in results {
        let mut span = Span::new("other", "verify");
        span.inputs = json!({"check": r.name, "checked": r.checked});
        span.outputs = json!(r.reason);
        span.error = if r.passed { None } else { Some(r.reason.clone()) };
        builder.push(span);
    }
    let all_passed = results.iter().all(|r| r.passed);
    let mut trace = builder.finish(
        if all_passed { "completed" } else { "failed" },
        json!(label),
        false,
    );
    if let Some(scope) = scope {
        trace.meta["out_of_scope_files"] = json!(scope.out_of_scope);
        trace.meta["in_scope_files"] = json!(scope.in_scope);
    }
    record_run_in_graph_and_memory(&trace, std::path::Path::new("oah-verify"));
    capture_lessons(&trace, None);
    capture_outcome(&trace, None);
    capture_artifact(&trace, None, Vec::new());
}

/// Record a finished run's outcome in the outcome ledger
/// (outcomes.rs) — the router's feedback path. Called at the
/// same points as `capture_lessons`. Best-effort, like the
/// graph/memory recording: a ledger failure is a warning, never
/// a run failure. Traces that name no provider (verify
/// bookkeeping traces) record nothing.
/// When a phase stopped as `waiting_human`, say what the human
/// must do — the bare stop label alone would leave the pause
/// unactionable (see humanwait.rs).
fn note_human_wait(phase: &str, outcome: &open_agent_harness::agent::RunOutcome) {
    if let Some(block) = &outcome.human_wait {
        eprintln!(
            "[oah orchestrate] {phase} phase is paused on a human action: {} (blocked command: {}) — do it in your terminal, then resume the phase session to retry the step",
            block.instructions, block.command
        );
    }
}

fn capture_outcome(trace: &Trace, eval: Option<&open_agent_harness::eval::EvalVerdict>) {
    if let Err(e) = open_agent_harness::outcomes::record_trace(trace, eval) {
        eprintln!("[oah] warning: outcome capture failed: {e}");
    }
}

/// Generate the run's artifact bundle (artifacts.rs): the
/// human-openable report (self-contained HTML + Markdown with
/// the run graph as Mermaid + meta.json) under the data dir's
/// artifacts folder. Called at the same points as
/// `capture_lessons`. Best-effort, like the other captures: an
/// artifact failure is a warning, never a run failure.
fn capture_artifact(
    trace: &Trace,
    review: Option<(
        open_agent_harness::artifacts::AxisSummary,
        open_agent_harness::artifacts::AxisSummary,
    )>,
    scope_incidental: Vec<String>,
) {
    let mut extras = open_agent_harness::artifacts::ArtifactExtras {
        review,
        scope_incidental,
        ..Default::default()
    };
    // Lessons this run produced or confirmed: the lessons store
    // keys them by trace ref (`trace:<trace_id>` in `evidence`).
    if let Ok(store) = LessonStore::open() {
        let needle = format!("trace:{}", trace.trace_id);
        extras.lessons = store
            .lessons()
            .iter()
            .filter(|l| l.evidence.iter().any(|e| e == &needle))
            .map(|l| {
                let status = match l.status {
                    open_agent_harness::lessons::LessonStatus::Established => "established",
                    open_agent_harness::lessons::LessonStatus::Candidate => "candidate",
                };
                format!("[{status}] {}", l.text)
            })
            .collect();
    }
    match open_agent_harness::artifacts::generate(trace, &extras) {
        Ok(dir) => eprintln!("[oah] artifact: {}", dir.display()),
        Err(e) => eprintln!("[oah] warning: artifact generation failed: {e}"),
    }
}

/// Capture self-improvement lessons from a finished run's trace
/// (lessons.rs). Best-effort, like the graph/memory recording: a
/// lessons failure is a warning, never a run failure.
fn capture_lessons(trace: &Trace, eval: Option<&open_agent_harness::eval::EvalVerdict>) {
    match LessonStore::open() {
        Ok(mut store) => match store.capture(trace, eval) {
            Ok(report) => {
                for l in &report.new_lessons {
                    eprintln!("[oah] lessons: new candidate — {l}");
                }
                for l in &report.promoted {
                    eprintln!("[oah] lessons: established — {l}");
                }
                // Established lessons are graph citizens too
                // (Lesson nodes; disposition edges are added
                // when a disposition is applied).
                for l in store.lessons() {
                    if l.status == open_agent_harness::lessons::LessonStatus::Established {
                        record_lesson_in_graph(l, None);
                    }
                }
            }
            Err(e) => eprintln!("[oah] warning: lesson capture failed: {e}"),
        },
        Err(e) => eprintln!("[oah] warning: could not open lessons store: {e}"),
    }
}

/// `oah discover [--import]`: report the MCP servers, skills, and
/// instruction files other tools already configured on this
/// machine; record them in the Agent Graph; optionally import the
/// MCP servers into ./oah.toml. Env VALUES are never printed —
/// names only (docs/DISCOVERY.md).
fn cmd_discover(import: bool) -> Result<i32> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("no home directory"))?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let report = discover::scan(&home, &cwd);
    for w in &report.warnings {
        eprintln!("[oah] discover: {w}");
    }
    let u = ui::out();
    let rich = u.rich;
    // Section header: a rule with a title when rich, the legacy
    // plain header line when not.
    let section = |plain: &str, title: &str| {
        if rich {
            println!("{}", u.rule(Some(title)));
        } else {
            println!("{plain}");
        }
    };
    let dim = |s: &str| u.paint(ui::Role::Faint, s);

    section(
        "MCP servers found in other tools' configs:",
        "MCP servers in other tools' configs",
    );
    if report.servers.is_empty() {
        println!("  (none)");
    }
    let mut current_label: Option<&str> = None;
    for s in &report.servers {
        if current_label != Some(s.source_label.as_str()) {
            if rich {
                let n = report
                    .servers
                    .iter()
                    .filter(|x| x.source_label == s.source_label)
                    .count();
                println!(
                    "  {} {}",
                    u.paint(ui::Role::Bold, &s.source_label),
                    dim(&format!("· {n} server(s)"))
                );
            } else {
                println!("  {}:", s.source_label);
            }
            current_label = Some(s.source_label.as_str());
        }
        let transport = if let Some(url) = &s.url {
            format!("http {url}")
        } else {
            let mut t = format!("stdio {}", s.command.as_deref().unwrap_or(""));
            if !s.args.is_empty() {
                t.push(' ');
                t.push_str(&s.args.join(" "));
            }
            t
        };
        if rich {
            println!(
                "    {} {} {}",
                u.mark(ui::Glyph::Dot, ui::Role::Accent),
                s.name,
                dim(&format!("— {transport}"))
            );
        } else {
            println!("    {} — {}", s.name, transport);
        }
        if !s.env.is_empty() {
            let names: Vec<&str> = s.env.iter().map(|e| e.key.as_str()).collect();
            if rich {
                println!("      {}", dim(&format!("env (names only): {}", names.join(", "))));
            } else {
                println!("      env (names only): {}", names.join(", "));
            }
        }
        if let Some(b) = &s.bearer_env {
            if rich {
                println!("      {}", dim(&format!("bearer <redacted> from env: {b}")));
            } else {
                println!("      bearer <redacted> from env: {b}");
            }
        }
    }

    let user_skills = open_agent_harness::auth::config_dir()
        .map(|d| d.join("skills"))
        .ok();
    let catalog = SkillCatalog::discover_all(&cwd, user_skills.as_deref(), Some(&home));
    for w in &catalog.warnings {
        eprintln!("[oah] skills: {w}");
    }
    section("\nSkills by source root:", "skills by source root");
    if catalog.skills.is_empty() {
        println!("  (none)");
    }
    let mut current_origin: Option<&str> = None;
    for s in &catalog.skills {
        if current_origin != Some(s.origin.label()) {
            if rich {
                let n = catalog
                    .skills
                    .iter()
                    .filter(|x| x.origin.label() == s.origin.label())
                    .count();
                println!(
                    "  {} {}",
                    u.paint(ui::Role::Bold, s.origin.label()),
                    dim(&format!("· {n} skill(s)"))
                );
            } else {
                println!("  {}:", s.origin.label());
            }
            current_origin = Some(s.origin.label());
        }
        if rich {
            println!(
                "    {} {}",
                u.mark(ui::Glyph::Dot, ui::Role::Accent),
                s.name
            );
        } else {
            println!("    {}", s.name);
        }
    }

    section(
        "\nInstruction files (first present wins):",
        "instruction files · first present wins",
    );
    let mut loaded: Option<String> = None;
    for name in discover::INSTRUCTION_FILES {
        let path = cwd.join(name);
        let exists = path.exists();
        if exists && loaded.is_none() {
            loaded = Some(name.to_string());
        }
        let size = if exists {
            std::fs::read_to_string(&path)
                .map(|t| format!(" — {} chars, {} lines", t.chars().count(), t.lines().count()))
                .unwrap_or_default()
        } else {
            String::new()
        };
        if rich {
            let glyph = if exists {
                u.mark(ui::Glyph::Check, ui::Role::Success)
            } else {
                u.mark(ui::Glyph::Cross, ui::Role::Faint)
            };
            let state = if exists { "present" } else { "absent" };
            let loaded_mark = if loaded.as_deref() == Some(name) {
                format!(" {}", u.chip("loaded", ui::Role::Accent))
            } else {
                String::new()
            };
            println!("  {glyph} {name} — {state}{loaded_mark}{}", dim(&size));
        } else {
            println!(
                "  {} — {}{}{}",
                name,
                if exists { "present" } else { "absent" },
                if loaded.as_deref() == Some(name) { " (loaded)" } else { "" },
                size
            );
        }
    }
    let hygiene = discover::steering_hygiene(&cwd);
    if !hygiene.is_empty() {
        section(
            "\nSteering-file hygiene (advisory — likely no-ops and sediment):",
            "steering-file hygiene · advisory",
        );
        for f in &hygiene {
            if rich {
                println!(
                    "  {} {}: {}",
                    u.mark(ui::Glyph::Warn, ui::Role::Warn),
                    u.paint(ui::Role::Bold, &f.file),
                    f.finding
                );
            } else {
                println!("  {}: {}", f.file, f.finding);
            }
        }
    }
    // Lessons flagged for pruning (disposition: prune) surface
    // here too — sediment is sediment, whether it sits in a
    // steering file or in the lessons store.
    if let Ok(store) = LessonStore::open() {
        let flagged = store.prune_flagged();
        if !flagged.is_empty() {
            section(
                "\nLessons flagged for pruning (disposition: prune):",
                "lessons flagged for pruning",
            );
            for l in flagged {
                if rich {
                    println!(
                        "  {} [{}] {}",
                        u.mark(ui::Glyph::Warn, ui::Role::Warn),
                        l.id,
                        l.text
                    );
                } else {
                    println!("  [{}] {}", l.id, l.text);
                }
            }
        }
    }

    // Graph-recorded discoveries (idempotent upserts).
    let mut records = discover::scan_records(&report);
    for s in &catalog.skills {
        records.push(discover::DiscoveryRecord {
            kind: "skill".to_string(),
            source: s.origin.slug().to_string(),
            name: s.name.clone(),
            detail: format!("{} — {}", s.origin.label(), s.path.display()),
            imported: false,
        });
    }
    if let Some(f) = discover::load_instructions(&cwd) {
        records.push(discover::DiscoveryRecord {
            kind: "instruction_file".to_string(),
            source: "project".to_string(),
            name: f.name.clone(),
            detail: format!("loaded from {}", f.path.display()),
            imported: false,
        });
    }
    match discover::record_discoveries(&records, "discover") {
        Ok(n) => {
            if rich {
                println!(
                    "\n{}",
                    dim(&format!("recorded {n} discoveries in the Agent Graph"))
                );
            } else {
                println!("\nrecorded {n} discoveries in the Agent Graph")
            }
        }
        Err(e) => eprintln!("[oah] discover: could not record discoveries in the graph: {e}"),
    }

    if import {
        // Per-project Claude servers belong to their own project:
        // importing another project's servers here would leak
        // them into this project's oah.toml and its runs. They
        // are reported as skipped, never silently dropped.
        let (applicable, foreign): (Vec<&discover::DiscoveredServer>, Vec<&discover::DiscoveredServer>) =
            report.servers.iter().partition(|s| s.applies_to(&cwd));
        let applicable: Vec<discover::DiscoveredServer> =
            applicable.into_iter().cloned().collect();
        let outcomes = discover::import_servers(&cwd, &applicable)?;
        section("\nImport into ./oah.toml:", "import into ./oah.toml");
        if outcomes.is_empty() && foreign.is_empty() {
            println!("  (nothing found to import)");
        }
        for s in &foreign {
            let proj = s
                .project
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            if rich {
                println!(
                    "  {} {} {}",
                    u.chip("skipped", ui::Role::Dim),
                    s.name,
                    dim(&format!("[{}]", s.source_label))
                );
            } else {
                println!("  {} — skipped [{}]", s.name, s.source_label);
            }
            println!(
                "      belongs to project {proj} — run `oah discover --import` there to import it"
            );
        }
        let mut imported_records = Vec::new();
        for o in &outcomes {
            let status = match o.status {
                discover::ImportStatus::Imported => "imported",
                discover::ImportStatus::SkippedDuplicate => "skipped (already configured)",
            };
            if rich {
                let chip = match o.status {
                    discover::ImportStatus::Imported => {
                        u.chip("imported", ui::Role::Success)
                    }
                    discover::ImportStatus::SkippedDuplicate => {
                        u.chip("skipped", ui::Role::Dim)
                    }
                };
                println!(
                    "  {} {} {}",
                    chip,
                    o.name,
                    dim(&format!("[{}]", o.source_label))
                );
            } else {
                println!("  {} — {} [{}]", o.name, status, o.source_label);
            }
            for note in &o.notes {
                println!("      {note}");
            }
            if o.status == discover::ImportStatus::Imported {
                if let Some(s) = report.servers.iter().find(|s| s.name == o.name) {
                    imported_records.push(discover::DiscoveryRecord {
                        kind: "mcp_server".to_string(),
                        source: s.source.clone(),
                        name: s.name.clone(),
                        detail: format!("imported into ./oah.toml from {}", s.source_label),
                        imported: true,
                    });
                }
            }
        }
        if !imported_records.is_empty() {
            if let Err(e) = discover::record_discoveries(&imported_records, "discover") {
                eprintln!("[oah] discover: could not record imports in the graph: {e}");
            }
        }
    }
    Ok(0)
}

/// `oah learn [--candidates]`: print the lessons store.
/// Record a lesson and (when applied) its disposition artifact
/// in the Agent Graph: a Lesson node, and on apply a Provenance
/// edge to the Artifact the disposition produced.
fn record_lesson_in_graph(
    lesson: &open_agent_harness::lessons::Lesson,
    artifact: Option<(&str, &str)>, // (path, description)
) {
    use open_agent_harness::graph::{Edge, EdgeType, Node, NodeType};
    let Ok(mut g) = open_agent_harness::graph::Graph::open() else {
        return;
    };
    let node = Node::new(
        format!("lesson:{}", lesson.id),
        NodeType::Lesson,
        lesson.text.clone(),
    )
    .with_attrs(json!({
        "kind": "lesson",
        "lesson_id": lesson.id,
        "lesson_kind": lesson.kind,
        "disposition": lesson.disposition.as_ref().map(|d| d.kind.label()),
        "disposition_status": lesson.disposition.as_ref().map(|d| format!("{:?}", d.status).to_lowercase()),
    }));
    let _ = g.add_node(node);
    if let (Some(d), Some((path, desc))) = (&lesson.disposition, artifact) {
        let artifact_id = format!("artifact:disposition-{}", lesson.id);
        let node = Node::new(&artifact_id, NodeType::Artifact, desc).with_attrs(json!({
            "kind": "disposition_artifact",
            "path": path,
            "disposition": d.kind.label(),
        }));
        let _ = g.add_node(node);
        let _ = g.add_edge(Edge::new(
            format!("lesson:{}", lesson.id),
            artifact_id,
            EdgeType::Provenance,
        ));
    }
}

/// Apply one established lesson's disposition. Each kind has its
/// own honesty rule (see `lessons::DispositionKind`): a check is
/// applied only after the canary + a real execution; a pointer
/// is only ever PREPARED (AGENTS.md belongs to the human-only
/// gate path); a prune is a flag, not an action.
fn apply_disposition(
    store: &mut LessonStore,
    lesson_id: &str,
    command: Option<&str>,
) -> Result<String> {
    use open_agent_harness::lessons::{
        propose_disposition, Disposition, DispositionKind, DispositionStatus, LessonStatus,
    };
    let lesson = store
        .lessons()
        .iter()
        .find(|l| l.id == lesson_id)
        .cloned()
        .ok_or_else(|| anyhow!("no lesson with id '{lesson_id}'"))?;
    if lesson.status != LessonStatus::Established {
        return Err(anyhow!(
            "lesson '{lesson_id}' is a candidate — dispositions apply to established lessons only"
        ));
    }
    let disposition = lesson
        .disposition
        .clone()
        .or_else(|| propose_disposition(&lesson.kind))
        .ok_or_else(|| {
            anyhow!("lesson '{lesson_id}' (kind {}) has no disposition to apply", lesson.kind)
        })?;
    if disposition.status == DispositionStatus::Applied {
        return Ok(format!("already applied: {}", disposition.detail));
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match disposition.kind {
        DispositionKind::Check => {
            let command = command.ok_or_else(|| {
                anyhow!("a check disposition needs --command \"<the guardrail check command>\"")
            })?;
            let name = format!("lesson-{}", &lesson.id[..lesson.id.len().min(8)]);
            let toml_path = cwd.join("oah.toml");
            let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
            let entry = format!(
                "\n[[checks]]\nname = \"{name}\"\ncommand = \"{escaped}\"\n"
            );
            let mut existing = std::fs::read_to_string(&toml_path).unwrap_or_default();
            if existing.contains(&format!("name = \"{name}\"")) {
                return Err(anyhow!(
                    "oah.toml already has a check named '{name}' — refusing to duplicate the guardrail"
                ));
            }
            existing.push_str(&entry);
            std::fs::write(&toml_path, existing)?;
            // The honesty gate: the machinery must pass its
            // canary, and the new check must actually execute
            // (a spawn failure is not a guardrail).
            let def = open_agent_harness::verify::CheckDef {
                name: name.clone(),
                command: command.to_string(),
                min_checked: 0,
                expect_fail_command: None,
            };
            let canary = open_agent_harness::verify::canary_self_test(&cwd);
            let results = open_agent_harness::verify::run_checks(&[def], &cwd);
            let executed = results
                .first()
                .map(|r| !r.reason.starts_with("failed to run check"))
                .unwrap_or(false);
            if canary.is_err() || !executed {
                // Roll the entry back out: an unverified
                // guardrail must not linger as if applied.
                let mut text = std::fs::read_to_string(&toml_path).unwrap_or_default();
                if let Some(pos) = text.rfind(&entry) {
                    text.truncate(pos);
                    let _ = std::fs::write(&toml_path, text);
                }
                return Err(anyhow!(
                    "check disposition NOT applied: canary self-test {} and the new check {} — the oah.toml entry was rolled back",
                    if canary.is_ok() { "passed" } else { "FAILED" },
                    if executed { "executed" } else { "did not execute" }
                ));
            }
            let detail = format!(
                "[[checks]] '{name}' in {} (canary passed; check executed: {})",
                toml_path.display(),
                results[0].reason
            );
            store.set_disposition(
                lesson_id,
                Disposition {
                    kind: DispositionKind::Check,
                    status: DispositionStatus::Applied,
                    detail: detail.clone(),
                },
            )?;
            let updated = store
                .lessons()
                .iter()
                .find(|l| l.id == lesson_id)
                .cloned()
                .unwrap();
            record_lesson_in_graph(&updated, Some((&toml_path.display().to_string(), "guardrail check in oah.toml")));
            Ok(format!("applied (check): {detail}"))
        }
        DispositionKind::Standard => {
            let path = store.dir().join("standards.md");
            let mut text = std::fs::read_to_string(&path).unwrap_or_else(|_| {
                "# Standards from established lessons\n\nAppended by `oah learn --apply` (disposition: standard). Read by the two-axis review's Standards axis.\n".to_string()
            });
            text.push_str(&format!("\n- {} (lesson {})\n", lesson.text, lesson.id));
            std::fs::write(&path, text)?;
            let detail = format!("appended to {}", path.display());
            store.set_disposition(
                lesson_id,
                Disposition {
                    kind: DispositionKind::Standard,
                    status: DispositionStatus::Applied,
                    detail: detail.clone(),
                },
            )?;
            let updated = store
                .lessons()
                .iter()
                .find(|l| l.id == lesson_id)
                .cloned()
                .unwrap();
            record_lesson_in_graph(&updated, Some((&path.display().to_string(), "lessons standards file")));
            Ok(format!("applied (standard): {detail}"))
        }
        DispositionKind::Pointer => {
            // PREPARED, never written to AGENTS.md itself:
            // steering files change through the human-only gate
            // path (the user, or a run they approve).
            let dir = cwd.join(".oah");
            std::fs::create_dir_all(&dir)?;
            let path = dir.join("pending-pointers.md");
            let mut text = std::fs::read_to_string(&path).unwrap_or_else(|_| {
                "# Pending AGENTS.md pointers\n\nPrepared by `oah learn --apply` (disposition: pointer). Move a line into AGENTS.md yourself — the harness never writes steering files silently.\n".to_string()
            });
            text.push_str(&format!("\n- {} (lesson {})\n", lesson.text, lesson.id));
            std::fs::write(&path, text)?;
            let detail = format!(
                "prepared in {} — move it into AGENTS.md through the human-only gate path",
                path.display()
            );
            store.set_disposition(
                lesson_id,
                Disposition {
                    kind: DispositionKind::Pointer,
                    status: DispositionStatus::Prepared,
                    detail: detail.clone(),
                },
            )?;
            let updated = store
                .lessons()
                .iter()
                .find(|l| l.id == lesson_id)
                .cloned()
                .unwrap();
            record_lesson_in_graph(&updated, Some((&path.display().to_string(), "prepared AGENTS.md pointer")));
            Ok(format!("prepared (pointer): {detail}"))
        }
        DispositionKind::Prune => Ok(
            "prune is a flag, not an action: this lesson is listed in `oah discover`'s hygiene report; pruning it (or the steering it points at) is a human edit".to_string(),
        ),
    }
}

fn cmd_learn(
    show_candidates: bool,
    apply: Option<String>,
    command: Option<String>,
) -> Result<i32> {
    use open_agent_harness::lessons::{Lesson, LessonStatus};
    fn print_lesson(l: &Lesson) {
        println!("  [{}] {}", l.kind, l.text);
        println!(
            "      id: {} | key: {} | evidence: {} | created: {:.0}",
            l.id,
            l.key,
            l.evidence.join(", "),
            l.created
        );
        if !l.origin.is_empty() {
            println!("      origin: {}", l.origin);
        }
        if let Some(c) = l.last_confirmed {
            println!("      last confirmed: {c:.0}");
        }
        if let Some(d) = &l.disposition {
            println!(
                "      disposition: {} ({:?}){}",
                d.kind.label(),
                d.status,
                if d.detail.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", d.detail)
                }
            );
        }
    }
    let mut store = LessonStore::open()?;
    if let Some(id) = &apply {
        match apply_disposition(&mut store, id, command.as_deref()) {
            Ok(msg) => {
                println!("lesson {id}: {msg}");
                return Ok(0);
            }
            Err(e) => {
                eprintln!("[oah] learn --apply: {e}");
                return Ok(2);
            }
        }
    }
    let established = store.established();
    let candidates: Vec<&Lesson> = store
        .lessons()
        .iter()
        .filter(|l| l.status == LessonStatus::Candidate)
        .collect();
    let u = ui::out();
    if u.rich {
        fn print_card(u: ui::Ui, l: &Lesson) {
            let (chip, accent) = match l.status {
                LessonStatus::Established => {
                    (u.chip("ESTABLISHED", ui::Role::Success), ui::Role::Success)
                }
                LessonStatus::Candidate => {
                    (u.chip("candidate", ui::Role::Warn), ui::Role::Warn)
                }
            };
            let mut body = ui::wrap(&l.text, u.width.saturating_sub(6));
            let mut meta = format!(
                "id {} · key {} · evidence {}",
                l.id,
                l.key,
                l.evidence.join(", ")
            );
            if !l.origin.is_empty() {
                meta.push_str(&format!(" · origin {}", l.origin));
            }
            if let Some(c) = l.last_confirmed {
                meta.push_str(&format!(" · last confirmed {c:.0}"));
            }
            body.push(u.paint(ui::Role::Faint, &meta));
            if let Some(d) = &l.disposition {
                body.push(format!(
                    "disposition: {} {}",
                    u.paint(ui::Role::Bold, d.kind.label()),
                    u.paint(
                        ui::Role::Dim,
                        &format!(
                            "({:?}){}",
                            d.status,
                            if d.detail.is_empty() {
                                String::new()
                            } else {
                                format!(" — {}", d.detail)
                            }
                        )
                    )
                ));
            }
            println!(
                "{}",
                u.panel(&format!("{chip} {}", l.kind), &body, accent)
            );
        }
        println!("{}", u.rule(Some("established lessons · injected into run prompts")));
        if established.is_empty() {
            println!(
                "{}",
                u.paint(
                    ui::Role::Dim,
                    "  (none yet — a lesson is established when a later run confirms it)"
                )
            );
        }
        for l in &established {
            print_card(u, l);
        }
        if show_candidates {
            println!(
                "\n{}",
                u.rule(Some("candidate lessons · not yet confirmed, never injected"))
            );
            if candidates.is_empty() {
                println!("{}", u.paint(ui::Role::Dim, "  (none)"));
            }
            for l in &candidates {
                print_card(u, l);
            }
        } else if !candidates.is_empty() {
            println!(
                "\n{}",
                u.paint(
                    ui::Role::Dim,
                    &format!(
                        "({} candidate lesson(s) not shown — `oah learn --candidates`)",
                        candidates.len()
                    )
                )
            );
        }
        return Ok(0);
    }
    println!("Established lessons (injected into run prompts):");
    if established.is_empty() {
        println!("  (none yet — a lesson is established when a later run confirms it)");
    }
    for l in &established {
        print_lesson(l);
    }
    if show_candidates {
        println!("\nCandidate lessons (not yet confirmed; never injected):");
        if candidates.is_empty() {
            println!("  (none)");
        }
        for l in &candidates {
            print_lesson(l);
        }
    } else if !candidates.is_empty() {
        println!(
            "\n({} candidate lesson(s) not shown — `oah learn --candidates`)",
            candidates.len()
        );
    }
    Ok(0)
}

fn discover_skill_catalog() -> SkillCatalog {
    let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let user_skills = open_agent_harness::auth::config_dir()
        .map(|d| d.join("skills"))
        .ok();
    SkillCatalog::discover_all(
        &project_root,
        user_skills.as_deref(),
        dirs::home_dir().as_deref(),
    )
}

fn cmd_skills_list() -> Result<i32> {
    let cfg = open_agent_harness::config::load()?;
    let settings = cfg.skills_settings();
    let catalog = discover_skill_catalog();
    for w in &catalog.warnings {
        eprintln!("[oah] skills: {w}");
    }
    if catalog.skills.is_empty() {
        println!(
            "no skills discovered. Skills live in ./.oah/skills/, ./skills/, ./.claude/skills/, ./.agents/skills/, ~/.config/oah/skills/, ~/.claude/skills/, or ~/.agents/skills/ — one directory per skill, each with a SKILL.md (frontmatter: name + description)."
        );
        return Ok(0);
    }
    let loadable = catalog.effective(&settings);
    let mode_of = |s: &open_agent_harness::skills::Skill| -> &'static str {
        if !settings.enabled {
            "disabled"
        } else if !loadable.iter().any(|l| l.name == s.name) {
            "not in allowlist"
        } else if s.disable_model_invocation {
            "user-invoked"
        } else {
            "model"
        }
    };
    let u = ui::out();
    if u.rich {
        let rows: Vec<Vec<String>> = catalog
            .skills
            .iter()
            .map(|s| {
                let mode = mode_of(s);
                let mode_cell = match mode {
                    "user-invoked" => u.paint(ui::Role::Accent, mode),
                    "model" => mode.to_string(),
                    _ => u.paint(ui::Role::Warn, mode),
                };
                vec![
                    s.name.clone(),
                    s.origin.label().to_string(),
                    mode_cell,
                    s.description.clone(),
                ]
            })
            .collect();
        println!(
            "{}",
            u.rule(Some(&format!(
                "skills · {} discovered",
                catalog.skills.len()
            )))
        );
        println!("{}", u.table(&["skill", "origin", "mode", "description"], &rows));
        return Ok(0);
    }
    for s in &catalog.skills {
        let marker = if !settings.enabled {
            " (skills disabled in oah.toml)"
        } else if !loadable.iter().any(|l| l.name == s.name) {
            " (not in [skills] allowlist)"
        } else if s.disable_model_invocation {
            " (user-invoked: not in the prompt listing; loads when named)"
        } else {
            ""
        };
        println!("{:<24} {}{}", s.name, s.description, marker);
        println!("{:<24} {} [{}]", "", s.path.display(), s.origin.label());
    }
    Ok(0)
}

/// The rich rendering of a wayfinder map: the destination at
/// the root, then a tree of sections — decisions so far (with
/// their answers), the claimable frontier, blocked tickets
/// (with what they wait on), claimed tickets, fog, and
/// out-of-scope entries. Same data as `map::render_map`; the
/// tree is the TTY dress.
fn print_map_tree(g: &open_agent_harness::graph::Graph, map: &str) {
    use open_agent_harness::map as wmap;
    let u = ui::out();
    let dest = g
        .nodes()
        .iter()
        .find(|n| {
            n.attrs.get("kind").and_then(|v| v.as_str()) == Some("map")
                && n.attrs.get("map").and_then(|v| v.as_str()) == Some(map)
        })
        .map(|n| {
            n.attrs
                .get("destination")
                .and_then(|v| v.as_str())
                .unwrap_or(&n.label)
                .to_string()
        });
    let Some(destination) = dest else {
        println!("no map '{map}'");
        return;
    };
    let all = wmap::tickets(g, map);
    let front = wmap::frontier(g, map);
    let decisions = wmap::decisions_so_far(g, map);
    let short_id = |id: &str| id.rsplit(':').next().unwrap_or(id).to_string();

    // Sections: (header, child lines). Rendered with tree
    // branches; the last section's children lose the vertical.
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    {
        let mut kids = Vec::new();
        for (q, a) in &decisions {
            kids.push(format!(
                "{q}\n{} {}",
                u.mark(ui::Glyph::Arrow, ui::Role::Success),
                u.paint(ui::Role::Dim, a)
            ));
        }
        if kids.is_empty() {
            kids.push(u.paint(ui::Role::Faint, "(none yet)"));
        }
        sections.push((
            format!(
                "{} decisions so far ({}) {}",
                u.mark(ui::Glyph::Check, ui::Role::Success),
                decisions.len(),
                u.paint(ui::Role::Faint, "— generated from closed tickets")
            ),
            kids,
        ));
    }
    {
        let mut kids = Vec::new();
        for t in &front {
            kids.push(format!(
                "[{} · {}] {} {}",
                t.ticket_type,
                t.mode,
                t.question,
                u.paint(ui::Role::Faint, &short_id(&t.id))
            ));
        }
        if kids.is_empty() {
            kids.push(u.paint(ui::Role::Faint, "(empty)"));
        }
        sections.push((
            format!(
                "{} frontier ({} claimable)",
                u.mark(ui::Glyph::Dot, ui::Role::Accent),
                front.len()
            ),
            kids,
        ));
    }
    let blocked: Vec<&wmap::MapTicket> = all
        .iter()
        .filter(|t| {
            t.role == "ticket" && t.status == "open" && !front.iter().any(|f| f.id == t.id)
        })
        .collect();
    if !blocked.is_empty() {
        let kids = blocked
            .iter()
            .map(|t| {
                format!(
                    "{} {}",
                    t.question,
                    u.paint(
                        ui::Role::Warn,
                        &format!("— waiting on {}", t.blocked_by.join(", "))
                    )
                )
            })
            .collect();
        sections.push((
            format!(
                "{} blocked ({})",
                u.mark(ui::Glyph::HollowDot, ui::Role::Warn),
                blocked.len()
            ),
            kids,
        ));
    }
    let claimed: Vec<&wmap::MapTicket> =
        all.iter().filter(|t| t.status == "claimed").collect();
    if !claimed.is_empty() {
        let kids = claimed
            .iter()
            .map(|t| format!("{} {}", t.question, u.paint(ui::Role::Faint, &short_id(&t.id))))
            .collect();
        sections.push((
            format!(
                "{} claimed ({}) {}",
                u.mark(ui::Glyph::HollowDot, ui::Role::Accent),
                claimed.len(),
                u.paint(ui::Role::Faint, "— in a session now")
            ),
            kids,
        ));
    }
    let fog: Vec<&wmap::MapTicket> = all.iter().filter(|t| t.role == "fog").collect();
    if !fog.is_empty() {
        let kids = fog
            .iter()
            .map(|t| u.paint(ui::Role::Dim, &t.question))
            .collect();
        sections.push((
            format!(
                "{} fog ({}) {}",
                u.mark(ui::Glyph::Fog, ui::Role::Warn),
                fog.len(),
                u.paint(
                    ui::Role::Faint,
                    "— too fuzzy to schedule, sharpen into tickets"
                )
            ),
            kids,
        ));
    }
    let oos: Vec<&wmap::MapTicket> =
        all.iter().filter(|t| t.role == "out_of_scope").collect();
    if !oos.is_empty() {
        let kids = oos
            .iter()
            .map(|t| u.paint(ui::Role::Dim, &t.question))
            .collect();
        sections.push((
            format!(
                "{} out of scope ({}) {}",
                u.mark(ui::Glyph::Blocked, ui::Role::Danger),
                oos.len(),
                u.paint(ui::Role::Faint, "— never on the frontier")
            ),
            kids,
        ));
    }

    println!(
        "{} {} {}",
        u.mark(ui::Glyph::Diamond, ui::Role::Accent),
        u.paint(ui::Role::Bold, &format!("map '{map}'")),
        u.paint(ui::Role::Faint, "— destination:")
    );
    println!("  {}", u.paint(ui::Role::Bold, &destination));
    let n = sections.len();
    for (i, (header, kids)) in sections.iter().enumerate() {
        let last = i + 1 == n;
        let branch = if last { u.tree_last() } else { u.tree_branch() };
        println!("{} {}", branch, header);
        let prefix = if last { "   " } else { "│  " };
        let kn = kids.len();
        for (j, kid) in kids.iter().enumerate() {
            let kbranch = if j + 1 == kn {
                u.tree_last()
            } else {
                u.tree_branch()
            };
            // A kid may carry continuation lines (a decision's
            // answer): the first line takes the branch, the rest
            // hang beneath it.
            let mut kid_lines = kid.lines();
            if let Some(first) = kid_lines.next() {
                println!(
                    "{prefix}{} {}",
                    kbranch,
                    ui::truncate(first, u.width.saturating_sub(8))
                );
            }
            for cont in kid_lines {
                println!(
                    "{prefix}   {}",
                    ui::truncate(cont, u.width.saturating_sub(11))
                );
            }
        }
    }
}

/// `oah skills lint`: the document checks from skills.rs, over
/// every discovered skill. Advisory only — findings print, the
/// exit code is 0 unless a skill is malformed (already a
/// discovery warning, printed above the findings).
fn cmd_map(action: MapAction) -> Result<i32> {
    use open_agent_harness::map as wmap;
    let dir = open_agent_harness::graph::default_dir()?;
    let mut g = open_agent_harness::graph::Graph::open_at(&dir)?;
    match action {
        MapAction::Create { name, destination } => {
            let destination = destination.join(" ");
            if destination.trim().is_empty() {
                return Err(anyhow::anyhow!("map create needs a destination"));
            }
            wmap::create_map(&mut g, &name, &destination)?;
            println!("map '{name}' created — destination: {destination}");
        }
        MapAction::Add {
            map,
            ticket_type,
            mode,
            blocked_by,
            question,
        } => {
            let question = question.join(" ");
            if question.trim().is_empty() {
                return Err(anyhow::anyhow!("map add needs a question"));
            }
            let id = wmap::add_ticket(&mut g, &map, &ticket_type, &mode, &question, &blocked_by)?;
            println!("ticket {id} added to map '{map}'");
        }
        MapAction::Fog { map, text } => {
            let id = wmap::add_fog(&mut g, &map, &text.join(" "))?;
            println!("fog {id} added to map '{map}'");
        }
        MapAction::OutOfScope { map, text } => {
            let id = wmap::add_out_of_scope(&mut g, &map, &text.join(" "))?;
            println!("out-of-scope {id} added to map '{map}'");
        }
        MapAction::Show { map, mermaid } => {
            if ui::out().rich {
                print_map_tree(&g, &map);
            } else {
                print!("{}", wmap::render_map(&g, &map));
            }
            if mermaid {
                println!("\n```mermaid");
                print!("{}", open_agent_harness::diagrams::render_map_mermaid(&g, &map));
                println!("```");
            }
        }
        MapAction::List => {
            let mut names: Vec<String> = g
                .nodes()
                .iter()
                .filter(|n| n.attrs.get("kind").and_then(|v| v.as_str()) == Some("map"))
                .filter_map(|n| {
                    n.attrs
                        .get("map")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
                .collect();
            names.sort();
            names.dedup();
            if names.is_empty() {
                println!("no maps yet — create one with: oah map create <name> <destination>");
            }
            for n in names {
                let open = wmap::frontier(&g, &n).len();
                println!("{n} — {open} ticket(s) on the frontier");
            }
        }
        MapAction::Claim { ticket, session } => {
            let session = session
                .or_else(|| std::env::var("OAH_SESSION").ok())
                .unwrap_or_else(|| "cli".to_string());
            wmap::claim_ticket(&mut g, &dir, &ticket, &session)?;
            println!("claimed {ticket} for session '{session}'");
        }
        MapAction::Resolve { ticket, answer } => {
            let answer = answer.join(" ");
            if answer.trim().is_empty() {
                return Err(anyhow::anyhow!("map resolve needs the decision as its answer"));
            }
            wmap::resolve_ticket(&mut g, &dir, &ticket, &answer)?;
            println!("resolved {ticket}: {answer}");
        }
    }
    Ok(0)
}

/// The `/grill` chat mode: build a decision tree with the model,
/// then settle it frontier by frontier — fact decisions are
/// delegated to subagent runs, decision questions go to the user
/// with the recommended answer attached (empty reply accepts
/// it). Ends by writing the settled tree as a BuildContract
/// file in the current directory.
async fn run_grill(
    agent: &mut Agent,
    writer: &mut SessionWriter,
    next_line: &mut dyn FnMut() -> Option<String>,
    topic: &str,
) -> Result<()> {
    use open_agent_harness::grill::{grill_prompt, parse_tree, slugify};
    let mut events = PrintEvents::new();
    let out = agent
        .run(
            "chat/grill",
            vec![Message::user_text(grill_prompt(topic))],
            Some(&mut *writer),
            &mut events,
        )
        .await?;
    let mut tree = parse_tree(topic, &out.final_text)?;
    let gu = ui::err();
    if gu.rich {
        eprintln!(
            "{}",
            gu.rule(Some(&format!(
                "grill · {} decision(s) mapped for '{topic}'",
                tree.decisions.len()
            )))
        );
    } else {
        eprintln!(
            "[oah] grill: {} decision(s) mapped for '{topic}'",
            tree.decisions.len()
        );
    }
    let mut round_no = 0usize;
    loop {
        // Facts on the frontier are delegated, never asked.
        let facts: Vec<(String, String)> = tree
            .frontier()
            .into_iter()
            .filter(|d| d.kind == "fact")
            .map(|d| (d.id.clone(), d.question.clone()))
            .collect();
        for (id, question) in &facts {
            if gu.rich {
                eprintln!(
                    "  {} {}",
                    gu.mark(ui::Glyph::Arrow, ui::Role::Accent),
                    gu.paint(ui::Role::Dim, &format!("finding out — {question}"))
                );
            } else {
                eprintln!("[oah] grill: finding out — {question}");
            }
            let mut ev = PrintEvents::new();
            let out = agent
                .run(
                    "chat/grill-fact",
                    vec![Message::user_text(format!(
                        "Find out the answer to this factual question. Reply with the answer in one or two sentences, no preamble.\n\n{question}"
                    ))],
                    Some(&mut *writer),
                    &mut ev,
                )
                .await?;
            let answer = out.final_text.trim().to_string();
            tree.settle(id, &answer)?;
            if gu.rich {
                eprintln!(
                    "  {} {question} {} {answer}",
                    gu.mark(ui::Glyph::Check, ui::Role::Success),
                    gu.glyph(ui::Glyph::Arrow)
                );
            } else {
                eprintln!("[oah] grill: {question} → {answer}");
            }
        }
        let round: Vec<(String, String, String)> = tree
            .frontier()
            .into_iter()
            .filter(|d| d.kind == "decision")
            .map(|d| (d.id.clone(), d.question.clone(), d.recommended.clone()))
            .collect();
        if round.is_empty() {
            break;
        }
        round_no += 1;
        if gu.rich {
            eprintln!(
                "\n{}",
                gu.rule(Some(&format!(
                    "round {round_no} · {} decision(s) on the frontier",
                    round.len()
                )))
            );
        } else {
            eprintln!("[oah] grill: {} decision(s) on the frontier this round", round.len());
        }
        for (n, (id, question, recommended)) in round.iter().enumerate() {
            if gu.rich {
                eprintln!(
                    "\n{} {}",
                    gu.paint(ui::Role::Accent, &format!("{}.", n + 1)),
                    gu.paint(ui::Role::Bold, question)
                );
                if !recommended.is_empty() {
                    eprintln!(
                        "   {} {} {}",
                        gu.chip("recommended", ui::Role::Accent),
                        recommended,
                        gu.paint(ui::Role::Faint, "(Enter accepts)")
                    );
                }
                eprint!(
                    "{} ",
                    gu.paint(ui::Role::Accent, &format!("[grill:{id}] ›"))
                );
            } else {
                eprintln!("\n[grill] {question}");
                if !recommended.is_empty() {
                    eprintln!("[grill] recommended: {recommended}  (Enter accepts)");
                }
                eprint!("[grill:{id}]> ");
            }
            let _ = std::io::Write::flush(&mut std::io::stderr());
            let answer = match next_line() {
                Some(l) => l.trim().to_string(),
                None => {
                    eprintln!("[oah] grill: input ended — writing the tree as it stands");
                    let path = format!("./grill-{}-contract.md", slugify(topic));
                    std::fs::write(&path, tree.render_contract())?;
                    eprintln!("[oah] grill: partial contract written to {path}");
                    return Ok(());
                }
            };
            let answer = if answer.is_empty() {
                if recommended.is_empty() {
                    eprintln!("[oah] grill: no recommendation to accept — type an answer");
                    continue;
                }
                recommended.clone()
            } else {
                answer
            };
            tree.settle(id, &answer)?;
        }
    }
    let path = format!("./grill-{}-contract.md", slugify(topic));
    std::fs::write(&path, tree.render_contract())?;
    println!(
        "[oah] grill complete: {} decision(s) settled — contract written to {path}",
        tree.decisions.len()
    );
    Ok(())
}

/// `oah audit-files`: the agent-context-file audit from
/// agentfiles.rs. Advisory only, like `oah skills lint` —
/// findings print, the exit code is 0, and no file is edited.
/// A `--cwd` that is not a directory is the one hard error:
/// silently auditing nothing would read as a clean bill.
/// The lock modes differ on purpose: `--write-lock` records
/// SHA-256 hashes in `.oah/agent-files.lock`, and
/// `--verify-lock` is a gate — a locked file that is missing
/// or differing exits non-zero, so CI catches instruction
/// bytes that changed without a reviewed lock update.
fn cmd_audit_files(cwd: Option<PathBuf>, write_lock: bool, verify_lock: bool) -> Result<i32> {
    use open_agent_harness::agentfiles;
    let dir = match cwd {
        Some(d) => d,
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    if !dir.is_dir() {
        return Err(anyhow!("audit-files: {} is not a directory", dir.display()));
    }
    if write_lock {
        let (path, entries) =
            agentfiles::write_lock(&dir).map_err(|e| anyhow!("audit-files: {e}"))?;
        for e in &entries {
            println!("locked {}  sha256:{}", e.name, e.sha256);
        }
        if entries.is_empty() {
            println!(
                "audit-files: no agent context files in {} (looked for {}) — \
                 wrote an empty lock, so a file added later shows as unverified.",
                dir.display(),
                agentfiles::AGENT_FILES.join(", ")
            );
        }
        println!(
            "audit-files: wrote {} with {} file(s) — commit the lock, and \
             regenerate it in the same change as any reviewed edit; \
             check with `oah audit-files --verify-lock`.",
            path.display(),
            entries.len()
        );
        return Ok(0);
    }
    if verify_lock {
        use agentfiles::LockStatus;
        let report =
            agentfiles::verify_lock(&dir).map_err(|e| anyhow!("audit-files: {e}"))?;
        for check in &report.checks {
            match check.status {
                LockStatus::Ok => println!("ok {}", check.name),
                LockStatus::Missing => println!(
                    "missing {} (locked sha256:{}, not on disk)",
                    check.name,
                    check.locked_sha256.as_deref().unwrap_or("?")
                ),
                LockStatus::Differing => match &check.actual_sha256 {
                    Some(actual) => println!(
                        "differing {} (locked sha256:{}, actual sha256:{actual})",
                        check.name,
                        check.locked_sha256.as_deref().unwrap_or("?")
                    ),
                    None => println!(
                        "differing {} (locked sha256:{}, present but unreadable)",
                        check.name,
                        check.locked_sha256.as_deref().unwrap_or("?")
                    ),
                },
                LockStatus::Unverified => println!(
                    "unverified {} (present, not in the lock — review it, then \
                     run `oah audit-files --write-lock`)",
                    check.name
                ),
            }
        }
        println!(
            "audit-files --verify-lock: {} ok, {} missing, {} differing, \
             {} unverified ({})",
            report.count(LockStatus::Ok),
            report.count(LockStatus::Missing),
            report.count(LockStatus::Differing),
            report.count(LockStatus::Unverified),
            report.lock_path.display()
        );
        if report.passed() {
            return Ok(0);
        }
        println!(
            "audit-files --verify-lock: FAILED — a locked instruction file \
             is missing or changed; review the change, then regenerate the \
             lock with `oah audit-files --write-lock` in the same commit."
        );
        return Ok(1);
    }
    let report = agentfiles::audit_dir(&dir);
    for w in &report.warnings {
        eprintln!("[oah] audit-files: {w}");
    }
    if report.files.is_empty() {
        println!(
            "audit-files: no agent context files in {} (looked for {}) — nothing to audit.",
            dir.display(),
            agentfiles::AGENT_FILES.join(", ")
        );
        return Ok(0);
    }
    for file in &report.files {
        if file.findings.is_empty() {
            println!(
                "{}: ok ({} lines, ~{} tokens)",
                file.name, file.lines, file.approx_tokens
            );
        } else {
            println!(
                "{}: {} lines, ~{} tokens",
                file.name, file.lines, file.approx_tokens
            );
            for f in &file.findings {
                match f.line {
                    Some(line) => {
                        println!("  - [{}] line {line}: {}", f.kind.as_str(), f.message)
                    }
                    None => println!("  - [{}] {}", f.kind.as_str(), f.message),
                }
                println!("    advice: {}", f.advice);
            }
        }
    }
    println!(
        "audit-files: {} file(s), {} finding(s) (advisory — audit never blocks a run; \
         archive before deleting, and move rules that must always hold into tests, \
         hooks, or permissions)",
        report.files.len(),
        report.total_findings()
    );
    Ok(0)
}

fn cmd_skills_lint() -> Result<i32> {
    let catalog = discover_skill_catalog();
    for w in &catalog.warnings {
        eprintln!("[oah] skills: {w}");
    }
    if catalog.skills.is_empty() {
        println!("no skills discovered — nothing to lint.");
        return Ok(0);
    }
    let mut total = 0usize;
    for lint in open_agent_harness::skills::lint_catalog(&catalog) {
        if lint.findings.is_empty() {
            println!("{}: ok", lint.skill);
        } else {
            total += lint.findings.len();
            println!("{}:", lint.skill);
            for f in &lint.findings {
                println!("  - {f}");
            }
        }
    }
    println!(
        "skills lint: {} skill(s), {} finding(s) (advisory — lint never blocks a run)",
        catalog.skills.len(),
        total
    );
    Ok(0)
}

fn cmd_memory(action: MemoryAction) -> Result<i32> {
    match action {
        MemoryAction::Consolidate {
            dry_run,
            json,
            stale_days,
        } => {
            let store = MemoryStore::open()?;
            let report = store.consolidation_report(stale_days);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(0);
            }
            // Advisory only, with or without --dry-run: nothing
            // here edits or deletes a record.
            let _ = dry_run;
            println!(
                "memory consolidate: {} record(s) — {} active (hot), {} superseded (cold archive); advisory only, nothing edited or deleted",
                report.total, report.active, report.superseded_cold
            );
            if report.nothing_pending {
                println!(
                    "nothing pending: no inbox captures, duplicate summaries, or stale episodic records (older than {} days) — consolidation fast-exit",
                    report.stale_days
                );
                return Ok(0);
            }
            if !report.pending_inbox.is_empty() {
                println!(
                    "pending inbox: {} capture(s) awaiting consolidation ({})",
                    report.pending_inbox.len(),
                    report.pending_inbox.join(", ")
                );
            }
            if !report.duplicate_groups.is_empty() {
                println!(
                    "duplicate active summaries: {} group(s)",
                    report.duplicate_groups.len()
                );
                for group in &report.duplicate_groups {
                    println!("- \"{}\" ({})", group.summary, group.ids.join(", "));
                }
            }
            if !report.stale_episodic.is_empty() {
                println!(
                    "stale episodic (older than {} days): {} record(s) ({})",
                    report.stale_days,
                    report.stale_episodic.len(),
                    report.stale_episodic.join(", ")
                );
            }
            println!(
                "act by appending a record that supersedes the ones to retire or merge — history is written, never rewritten"
            );
            Ok(0)
        }
        MemoryAction::Audit => {
            let store = MemoryStore::open()?;
            let findings = store.audit();
            if findings.is_empty() {
                println!("memory audit: no findings — standing memory is supported");
            } else {
                for f in &findings {
                    println!("- {f}");
                }
                println!("memory audit: {} finding(s)", findings.len());
            }
            Ok(0)
        }
        MemoryAction::Rate { id, score, note } => {
            let mut store = MemoryStore::open()?;
            match store.rate(&id, score, note.as_deref()) {
                Ok(_) => {
                    let (avg, count) = store.rating_for(&id).unwrap_or((0.0, 0));
                    println!("rated {id} {score}/5 (average {avg:.1} over {count} rating(s))");
                    Ok(0)
                }
                Err(e) => {
                    println!("{e}");
                    Ok(2)
                }
            }
        }
        MemoryAction::List { kind, scope } => {
            let Some(kind) = MemoryKind::parse(&kind) else {
                println!("unknown kind '{kind}' (episodic, fact, decision, constraint, intention, procedure)");
                return Ok(2);
            };
            let store = MemoryStore::open()?;
            let rows: Vec<_> = store
                .active_of_kind(kind)
                .into_iter()
                .filter(|r| {
                    open_agent_harness::memory::scope_applies(
                        r.scope.as_deref(),
                        scope.as_deref(),
                    )
                })
                .collect();
            if rows.is_empty() {
                println!("no active {} memories", kind.as_str());
                return Ok(0);
            }
            for r in rows {
                println!("[{}] {} ({})", r.kind.as_str(), r.summary, r.id);
            }
            Ok(0)
        }
        MemoryAction::Search {
            query,
            limit,
            kind,
            scope,
        } => {
            let store = MemoryStore::open()?;
            let hits = match &kind {
                Some(k) => match MemoryKind::parse(k) {
                    Some(parsed) => store
                        .search_scoped(&query, usize::MAX, scope.as_deref())
                        .into_iter()
                        .filter(|h| h.record.kind == parsed)
                        .take(limit)
                        .collect(),
                    None => {
                        println!("unknown kind '{k}' (episodic, fact, decision, constraint, intention, procedure)");
                        return Ok(2);
                    }
                },
                None => store.search_scoped(&query, limit, scope.as_deref()),
            };
            if hits.is_empty() {
                println!("no memories match '{query}'");
                return Ok(0);
            }
            for h in hits {
                println!(
                    "[{} · {:.2}] {} (run {}, verdict {:?})",
                    h.record.kind.as_str(),
                    h.score,
                    h.record.summary,
                    h.record.source_run,
                    h.record.verdict
                );
                if !h.record.files.is_empty() {
                    println!("  files: {}", h.record.files.join(", "));
                }
                if let Some(sig) = &h.record.failure_signature {
                    println!("  failure: {sig}");
                }
            }
            Ok(0)
        }
    }
}

/// `oah graph summary`: node/edge counts by type, plus the
/// invariant status as a chip. A counts table on a TTY; plain
/// lines when piped (this command is new — its plain form is
/// the simple one).
fn print_graph_summary(graph: &Graph) {
    use std::collections::BTreeMap;
    let u = ui::out();
    let mut node_counts: BTreeMap<String, usize> = BTreeMap::new();
    for n in graph.nodes() {
        *node_counts.entry(format!("{:?}", n.node_type)).or_default() += 1;
    }
    let mut edge_counts: BTreeMap<String, usize> = BTreeMap::new();
    for e in graph.edges() {
        *edge_counts.entry(format!("{:?}", e.edge_type)).or_default() += 1;
    }
    let violations = graph.verify_invariants();
    if u.rich {
        let mut rows: Vec<Vec<String>> = Vec::new();
        for (k, v) in &node_counts {
            rows.push(vec![format!("node · {k}"), format!("{v}")]);
        }
        for (k, v) in &edge_counts {
            rows.push(vec![format!("edge · {k}"), format!("{v}")]);
        }
        rows.push(vec![
            "total".to_string(),
            format!(
                "{} nodes · {} edges",
                graph.nodes().len(),
                graph.edges().len()
            ),
        ]);
        let status = if violations.is_empty() {
            u.chip("invariants OK", ui::Role::Success)
        } else {
            u.chip(
                &format!("{} invariant violation(s)", violations.len()),
                ui::Role::Danger,
            )
        };
        let mut body = vec![u.table(&["kind", "count"], &rows)];
        body.push(format!("status  {status}"));
        println!("{}", u.panel("agent graph", &body, ui::Role::Accent));
    } else {
        for (k, v) in &node_counts {
            println!("node {k}: {v}");
        }
        for (k, v) in &edge_counts {
            println!("edge {k}: {v}");
        }
        println!(
            "total: {} nodes, {} edges",
            graph.nodes().len(),
            graph.edges().len()
        );
        if violations.is_empty() {
            println!("invariants: OK");
        } else {
            println!("invariants: {} violation(s)", violations.len());
        }
    }
}

/// `oah ui preview`: one of each element, rendered with the
/// preview Ui (rich even when piped — it is a design surface —
/// but color still honors NO_COLOR / OAH_NO_COLOR / --no-color,
/// and glyphs honor OAH_ASCII). No agent runs, nothing is read
/// or written.
fn cmd_ui_preview() -> Result<i32> {
    let u = ui::preview();
    println!(
        "{}",
        u.paint(
            ui::Role::Dim,
            "oah ui preview — every element below is rendered by src/ui.rs"
        )
    );
    // Banner-style panel.
    let body = u.kv(&[
        ("model".to_string(), "anthropic / claude-sonnet-4-5".to_string()),
        (
            "session".to_string(),
            ui::truncate_middle("/home/user/.local/share/oah/sessions/session-2026-12-03.jsonl", 52),
        ),
        ("tools".to_string(), "24 (9 external)".to_string()),
        ("skills".to_string(), "8 discovered".to_string()),
    ]);
    println!(
        "\n{}",
        u.panel(
            &format!("oah · OpenAgentHarness v{}", env!("CARGO_PKG_VERSION")),
            &body,
            ui::Role::Accent
        )
    );
    // Chips.
    println!(
        "\nchips  {} {} {} {} {}",
        u.chip("PASS", ui::Role::Success),
        u.chip("FAIL", ui::Role::Danger),
        u.chip("WARN", ui::Role::Warn),
        u.chip("ESTABLISHED", ui::Role::Success),
        u.chip("candidate", ui::Role::Warn)
    );
    // Table.
    let table = u.table(
        &["skill", "origin", "mode", "description"],
        &[
            vec![
                "coding-discipline".to_string(),
                "oah built-in".to_string(),
                "model".to_string(),
                "Working discipline for writing or refactoring code".to_string(),
            ],
            vec![
                "improve-codebase-architecture".to_string(),
                "oah built-in".to_string(),
                "user-invoked".to_string(),
                "Scan a codebase for deepening opportunities".to_string(),
            ],
            vec![
                "tdd".to_string(),
                "oah built-in".to_string(),
                "model".to_string(),
                "Tests at pre-agreed seams only".to_string(),
            ],
        ],
    );
    println!("\n{}", u.rule(Some("table")));
    println!("{table}");
    // Tree.
    println!("\n{}", u.rule(Some("tree (oah map)")));
    let tree_lines = [
        format!(
            "{} destination: ship the payments rework",
            u.mark(ui::Glyph::Diamond, ui::Role::Accent)
        ),
        format!(
            "{} {} decisions so far (1)",
            u.tree_branch(),
            u.mark(ui::Glyph::Check, ui::Role::Success)
        ),
        format!(
            "{}   which queue? {} durable queue",
            u.tree_vert(),
            u.mark(ui::Glyph::Arrow, ui::Role::Faint)
        ),
        format!(
            "{} {} frontier (1 claimable)",
            u.tree_branch(),
            u.mark(ui::Glyph::Dot, ui::Role::Accent)
        ),
        format!(
            "{}   {} [task · HITL] pick the retry policy",
            u.tree_vert(),
            u.tree_last()
        ),
        format!(
            "{} {} fog (1)",
            u.tree_last(),
            u.mark(ui::Glyph::Fog, ui::Role::Warn)
        ),
        format!(
            "   {} {} maybe a mobile app someday",
            u.tree_last(),
            u.paint(ui::Role::Faint, "·")
        ),
    ];
    for l in &tree_lines {
        println!("{l}");
    }
    // Progress + humanizers.
    println!("\n{}", u.rule(Some("progress + numbers")));
    println!("checks  {}", u.progress_bar(7, 10, 24));
    println!(
        "tokens  {} in · {} out · cost {} · took {}",
        ui::human_tokens(12_300),
        ui::human_tokens(4_500),
        ui::human_cost(Some(0.0123)),
        ui::human_duration(std::time::Duration::from_secs(125))
    );
    // Summary panel.
    let summary = u.kv(&[
        (
            "stop".to_string(),
            u.chip("completed", ui::Role::Success),
        ),
        ("steps".to_string(), "12".to_string()),
        (
            "tokens".to_string(),
            format!("{} in · {} out", ui::human_tokens(12_300), ui::human_tokens(4_500)),
        ),
        ("cost".to_string(), ui::human_cost(Some(0.0123))),
    ]);
    println!("\n{}", u.panel("run summary", &summary, ui::Role::Accent));
    // Error panel.
    println!(
        "\n{}",
        u.panel(
            "provider error",
            &["the provider returned 429: rate limit exceeded".to_string()],
            ui::Role::Danger
        )
    );
    Ok(0)
}

/// `oah stats [--days N]`: the usage rollup. Run counts and
/// strong-success rates come from the outcomes ledger; tokens
/// and cost from the trace files; unknown cost is a count of
/// its own, never folded into the dollar sum (stats.rs).
/// The checkpoint store key for a session file: its stem, so a
/// session and its checkpoints share a name.
fn checkpoint_key(session_path: &Path) -> String {
    session_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "session".to_string())
}

/// Attach a fresh checkpoint store to an agent, keyed by its
/// session file. Returns the shared store (chat keeps it across
/// turns). Best-effort: a store that cannot be opened disables
/// checkpoints for the run with a warning, never fails it.
fn attach_checkpoint_store(
    session_path: &Path,
) -> Option<Arc<std::sync::Mutex<open_agent_harness::checkpoints::CheckpointStore>>> {
    match open_agent_harness::checkpoints::CheckpointStore::open(&checkpoint_key(session_path)) {
        Ok(store) => Some(Arc::new(std::sync::Mutex::new(store))),
        Err(e) => {
            eprintln!("[oah] warning: checkpoints unavailable: {e}");
            None
        }
    }
}

/// Begin a checkpoint on the store for the turn/run about to
/// start. Best-effort like the other captures.
fn begin_checkpoint(
    store: &Arc<std::sync::Mutex<open_agent_harness::checkpoints::CheckpointStore>>,
    label: &str,
    cwd: &Path,
    message_count: usize,
) {
    if let Ok(mut store) = store.lock() {
        if let Err(e) = store.begin(label, cwd, message_count) {
            eprintln!("[oah] warning: could not open a checkpoint: {e}");
        }
    }
}

/// `oah rewind`: list checkpoints or restore one. Restoring is
/// files-only here — conversation rewind lives in chat's
/// `/rewind`, where the live message list exists.
fn cmd_rewind(session: Option<PathBuf>, list: bool, checkpoint: Option<String>) -> Result<i32> {
    use open_agent_harness::checkpoints::CheckpointStore;
    let store = match &session {
        Some(path) => CheckpointStore::open(&checkpoint_key(path))?,
        None => {
            // The most recently modified store directory.
            let root = CheckpointStore::stores_root()?;
            let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
            if let Ok(rd) = std::fs::read_dir(&root) {
                for e in rd.flatten() {
                    if e.path().is_dir() {
                        if let Ok(m) = e.metadata() {
                            let modified = m.modified().unwrap_or(std::time::UNIX_EPOCH);
                            if newest.as_ref().is_none_or(|(t, _)| modified > *t) {
                                newest = Some((modified, e.path()));
                            }
                        }
                    }
                }
            }
            match newest {
                Some((_, dir)) => CheckpointStore::open_at(dir)?,
                None => {
                    println!("no checkpoints recorded yet — checkpoints are taken automatically before run/chat turns that edit files");
                    return Ok(0);
                }
            }
        }
    };
    let metas = store.list()?;
    if metas.is_empty() {
        println!("no checkpoints in this store yet");
        return Ok(0);
    }
    if list {
        for m in &metas {
            println!(
                "{}  {} file(s)  {}",
                m.id,
                m.files,
                ui::truncate(&m.label, 60)
            );
        }
        return Ok(0);
    }
    let id = match checkpoint {
        Some(id) => id,
        None => metas.last().unwrap().id.clone(),
    };
    let report = store.restore(&id)?;
    println!(
        "rewound to {id}: {} file(s) restored, {} created file(s) deleted",
        report.restored.len(),
        report.deleted.len()
    );
    for f in &report.restored {
        println!("  restored: {f}");
    }
    for f in &report.deleted {
        println!("  deleted:  {f}");
    }
    for f in &report.unrestored {
        println!("  NOT restored: {f}");
    }
    if !report.unrestored.is_empty() {
        println!("note: files listed as NOT restored were recorded but not snapshotted (see the reason); git is the undo for those");
    }
    println!("note: only changes made through the write/edit tools are tracked; shell-command changes are not rewound");
    Ok(0)
}

fn cmd_stats(days: u32) -> Result<i32> {
    use open_agent_harness::stats as st;
    let outcomes_path = open_agent_harness::outcomes::default_outcomes_path()?;
    let records = open_agent_harness::outcomes::load_records_at(&outcomes_path);
    let traces_dir = st::default_traces_dir()?;
    let facts = st::load_trace_facts(&traces_dir);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let report = st::aggregate(&records, &facts, days, now);
    if report.is_empty() {
        println!(
            "no runs recorded yet in the last {days} days — stats read the outcomes ledger and trace files (try: oah run \"say hi\")"
        );
        return Ok(0);
    }
    let rate = |r: Option<f64>| {
        r.map(|x| format!("{:.0}%", x * 100.0))
            .unwrap_or_else(|| "—".to_string())
    };
    let cost_note = |known: f64, unknown_runs: u32| {
        if unknown_runs > 0 {
            format!(
                "{} (+ {} run{} with unknown cost)",
                ui::human_cost(Some(known)),
                unknown_runs,
                if unknown_runs == 1 { "" } else { "s" }
            )
        } else {
            ui::human_cost(Some(known))
        }
    };
    let u = ui::out();
    if u.rich {
        let lines = u.kv(&[
            ("runs".to_string(), report.total_runs.to_string()),
            (
                "tokens".to_string(),
                format!(
                    "{} in / {} out",
                    ui::human_tokens(report.total_tokens_in),
                    ui::human_tokens(report.total_tokens_out)
                ),
            ),
            (
                "cost".to_string(),
                cost_note(report.total_known_cost, report.total_unknown_cost_runs),
            ),
        ]);
        println!(
            "{}",
            u.panel(&format!("stats — last {} days", report.days), &lines, ui::Role::Accent)
        );
        let rows: Vec<Vec<String>> = report
            .models
            .iter()
            .map(|m| {
                vec![
                    format!("{}/{}", m.provider, m.model),
                    m.runs.to_string(),
                    rate(m.success_rate()),
                    format!(
                        "{} / {}",
                        ui::human_tokens(m.tokens_in),
                        ui::human_tokens(m.tokens_out)
                    ),
                    cost_note(m.known_cost, m.unknown_cost_runs),
                ]
            })
            .collect();
        println!(
            "{}",
            u.table(&["model", "runs", "strong success", "tokens in/out", "cost"], &rows)
        );
        if !report.classes.is_empty() {
            let rows: Vec<Vec<String>> = report
                .classes
                .iter()
                .map(|c| {
                    vec![
                        c.class.clone(),
                        c.runs.to_string(),
                        rate(c.success_rate()),
                    ]
                })
                .collect();
            println!("{}", u.table(&["task class", "runs", "strong success"], &rows));
        }
    } else {
        println!("stats — last {} days", report.days);
        println!("runs: {}", report.total_runs);
        println!(
            "tokens: {} in / {} out",
            report.total_tokens_in, report.total_tokens_out
        );
        println!(
            "cost: {}",
            cost_note(report.total_known_cost, report.total_unknown_cost_runs)
        );
        println!("\nby model:");
        for m in &report.models {
            println!(
                "  {}/{} — {} runs, strong success {}, tokens {} in / {} out, cost {}",
                m.provider,
                m.model,
                m.runs,
                rate(m.success_rate()),
                m.tokens_in,
                m.tokens_out,
                cost_note(m.known_cost, m.unknown_cost_runs)
            );
        }
        if !report.classes.is_empty() {
            println!("\nby task class:");
            for c in &report.classes {
                println!(
                    "  {} — {} runs, strong success {}",
                    c.class,
                    c.runs,
                    rate(c.success_rate())
                );
            }
        }
    }
    Ok(0)
}

/// `oah artifacts [list|show <id>]`: the run artifact bundles.
/// Listing reads each bundle's meta.json (never the reports);
/// `show` prints the bundle's paths and — when piped — the
/// Markdown report itself, which is the script-friendly form.
fn cmd_artifacts(action: Option<ArtifactsAction>) -> Result<i32> {
    use open_agent_harness::artifacts as art;
    let root = art::artifacts_root()?;
    match action.unwrap_or(ArtifactsAction::List) {
        ArtifactsAction::List => {
            let bundles = art::list_bundles(&root);
            if bundles.is_empty() {
                println!("no artifacts yet — every completed run leaves one (try: oah run \"say hi\")");
                return Ok(0);
            }
            let u = ui::out();
            if u.rich {
                let rows: Vec<Vec<String>> = bundles
                    .iter()
                    .map(|(m, _)| {
                        vec![
                            m.id.clone(),
                            art::fmt_ts(m.started_at),
                            ui::truncate(&m.task.replace('\n', " "), 44),
                            format!("{}/{}", m.provider, m.model),
                            u.chip(
                                &m.status,
                                if m.status == "completed" {
                                    ui::Role::Success
                                } else {
                                    ui::Role::Danger
                                },
                            ),
                        ]
                    })
                    .collect();
                println!(
                    "{}",
                    u.table(&["run", "when", "task", "model", "outcome"], &rows)
                );
            } else {
                for (m, _) in &bundles {
                    println!(
                        "{}  {}  {}/{}  {}  {}",
                        m.id,
                        art::fmt_ts(m.started_at),
                        m.provider,
                        m.model,
                        m.status,
                        ui::truncate(&m.task.replace('\n', " "), 60)
                    );
                }
            }
            Ok(0)
        }
        ArtifactsAction::Show { id } => {
            let Some(dir) = art::find_bundle(&root, &id) else {
                eprintln!("[oah] artifacts: no bundle '{id}' (see: oah artifacts)");
                return Ok(1);
            };
            println!("bundle: {}", dir.display());
            let mut files: Vec<PathBuf> = ["report.html", "report.md", "meta.json"]
                .iter()
                .map(|f| dir.join(f))
                .filter(|p| p.exists())
                .collect();
            if let Ok(entries) = std::fs::read_dir(&dir) {
                let mut mmds: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().map(|x| x == "mmd").unwrap_or(false))
                    .collect();
                mmds.sort();
                files.append(&mut mmds);
            }
            for f in &files {
                println!("  {}", f.display());
            }
            if !ui::out().rich {
                let md = std::fs::read_to_string(dir.join("report.md")).unwrap_or_default();
                println!("\n{md}");
            }
            Ok(0)
        }
    }
}

/// `oah sessions [list|resume <n>]`: browse the chat sessions
/// in the sessions directory. The list is newest first,
/// numbered from 1; the number is the handle `resume` (and
/// `oah chat --resume <n>`) takes. Corrupt session files are
/// listed with an unknown message count rather than dropped.
/// A session still waiting on a human decision says so on its
/// line (count and kind only) until the decision is answered.
fn cmd_sessions_list() -> Result<i32> {
    let entries = session::list_sessions()?;
    if entries.is_empty() {
        println!("no sessions yet — start one with: oah chat");
        return Ok(0);
    }
    let when = |e: &session::SessionEntry| {
        let secs = e
            .modified
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        open_agent_harness::artifacts::fmt_ts(secs)
    };
    let file_name = |e: &session::SessionEntry| {
        e.path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    };
    let u = ui::out();
    if u.rich {
        let rows: Vec<Vec<String>> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let count = match e.message_count {
                    Some(n) => n.to_string(),
                    None => u.paint(ui::Role::Danger, "?"),
                };
                let snippet = e
                    .first_user_snippet
                    .clone()
                    .unwrap_or_else(|| {
                        if e.message_count.is_none() {
                            "(unreadable session file)".to_string()
                        } else {
                            "(no user message)".to_string()
                        }
                    });
                vec![
                    format!("#{}", i + 1),
                    when(e),
                    count,
                    ui::truncate(&snippet, 44),
                    if e.pending.count > 0 {
                        u.paint(ui::Role::Warn, &e.pending.summary())
                    } else {
                        String::new()
                    },
                    if e.errors.total > 0 {
                        e.errors.summary()
                    } else {
                        String::new()
                    },
                    file_name(e),
                ]
            })
            .collect();
        println!(
            "{}",
            u.table(
                &[
                    "#",
                    "when",
                    "messages",
                    "first message",
                    "pending",
                    "errors",
                    "file",
                ],
                &rows,
            )
        );
        let waiting = entries.iter().filter(|e| e.pending.count > 0).count();
        if waiting > 0 {
            println!(
                "{}",
                u.paint(
                    ui::Role::Warn,
                    &format!(
                        "{waiting} session{} waiting on a human decision — resume to answer",
                        if waiting == 1 { " is" } else { "s are" }
                    ),
                )
            );
        }
        println!("resume one with: oah sessions resume <n>  (or: oah chat --resume <n>)");
    } else {
        for (i, e) in entries.iter().enumerate() {
            let count = match e.message_count {
                Some(n) => n.to_string(),
                None => "?".to_string(),
            };
            let snippet = e
                .first_user_snippet
                .clone()
                .unwrap_or_else(|| {
                    if e.message_count.is_none() {
                        "(unreadable session file)".to_string()
                    } else {
                        "(no user message)".to_string()
                    }
                });
            let usage = if e.usage.requests > 0 {
                let cache = e
                    .usage
                    .cache_hit_rate()
                    .map(|r| format!(", {:.0}% cache", r * 100.0))
                    .unwrap_or_default();
                format!(
                    "  [{} tok in / {} out{}]",
                    e.usage.usage.input_tokens, e.usage.usage.output_tokens, cache
                )
            } else {
                String::new()
            };
            let errors = if e.errors.total > 0 {
                format!("  [errors: {}]", e.errors.summary())
            } else {
                String::new()
            };
            // A decision still waiting on the human stays on
            // the line until it is answered — count and kind
            // only, never the blocked command or instructions.
            let pending = if e.pending.count > 0 {
                format!("  [{}]", e.pending.summary())
            } else {
                String::new()
            };
            println!(
                "{}  {}  {} msgs  {}  {}{}{}{}",
                i + 1,
                when(e),
                count,
                ui::truncate(&snippet, 60),
                file_name(e),
                usage,
                errors,
                pending
            );
        }
        let waiting = entries.iter().filter(|e| e.pending.count > 0).count();
        if waiting > 0 {
            println!(
                "{waiting} session{} waiting on a human decision — resume to answer",
                if waiting == 1 { " is" } else { "s are" }
            );
        }
    }
    Ok(0)
}

/// `oah issues`: the read-only view over the harness issues
/// past auto runs recorded in their state files (see
/// autonomous.rs `collect_harness_issues`).
fn cmd_issues(limit: usize) -> Result<i32> {
    let dir = session::sessions_dir()?;
    let found = open_agent_harness::autonomous::collect_harness_issues(&dir, limit);
    print!(
        "{}",
        open_agent_harness::autonomous::render_harness_issues(&found)
    );
    Ok(0)
}

async fn cmd_sessions(action: Option<SessionsAction>) -> Result<i32> {
    match action.unwrap_or(SessionsAction::List) {
        SessionsAction::List => cmd_sessions_list(),
        SessionsAction::Handoff { number } => {
            let path = session::resolve_session_number(number)?;
            print!("{}", session::render_handoff(&path)?);
            Ok(0)
        }
        SessionsAction::Resume { number } => {
            let path = session::resolve_session_number(number)?;
            // A plain chat over the resolved file — the same
            // resume path `oah chat --resume <file>` takes,
            // resumed-count line included.
            let args = RunArgs {
                task: None,
                provider: None,
                model: None,
                base_url: None,
                spec: None,
                require_spec: false,
                max_steps: None,
                budget_tokens: None,
                budget_cost: None,
                session: None,
                resume: Some(path),
                trace_out: None,
                eval: false,
                stream: false,
                approve_all: false,
                ask: false,
                cwd: None,
                script: None,
                single_model: false,
                sandbox: None,
                scope: Vec::new(),
                plan: false,
                no_checkpoints: false,
                no_code_index: false,
                until_done: false,
                lean: false,
                standard: false,
                bash_only: false,
                scratchpad: false,
                tool_index: false,
        self_manage: false,
            };
            cmd_run(args, true).await
        }
    }
}

/// Resolve the repo root for `oah code *`: the Git top-level of
/// --cwd (or the current dir), falling back to the directory
/// itself when it is not a work tree (the walker then applies
/// its built-in skip list instead of .gitignore).
fn code_repo_root(cwd: &Option<PathBuf>) -> Result<PathBuf> {
    let dir = match cwd {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    let dir = dir.canonicalize().unwrap_or(dir);
    Ok(open_agent_harness::worktree::repo_root(&dir).unwrap_or(dir))
}

fn cmd_code(action: CodeAction) -> Result<i32> {
    use open_agent_harness::codeindex as ci;
    let cfg = open_agent_harness::config::load()?;
    let settings = cfg.code_settings();
    match action {
        CodeAction::Index { cwd } => {
            let root = code_repo_root(&cwd)?;
            let (_index, report) = ci::refresh(&root, &settings)?;
            println!(
                "code index for {} — {} files, {} symbols",
                root.display(),
                report.total_files,
                report.total_symbols
            );
            println!(
                "  {} parsed, {} reused (unchanged), {} removed, {} skipped (over the {}-byte cap)",
                report.parsed,
                report.reused,
                report.removed,
                report.skipped_large,
                settings.max_file_bytes
            );
            if report.truncated {
                println!(
                    "  note: file cap of {} reached — the index is truncated; raise [code] max_files to widen it",
                    settings.max_files
                );
            }
            Ok(0)
        }
        CodeAction::Map { focus, budget, cwd } => {
            let root = code_repo_root(&cwd)?;
            let index = load_or_build_index(&root, &settings)?;
            let view = std::sync::Arc::new(index).view();
            let budget = budget.unwrap_or(settings.map_max_chars);
            print!("{}", ci::render_map(&view, focus.as_deref(), budget));
            Ok(0)
        }
        CodeAction::Search { symbol, kind, cwd } => {
            let root = code_repo_root(&cwd)?;
            let index = load_or_build_index(&root, &settings)?;
            let view = std::sync::Arc::new(index).view();
            print!("{}", ci::search_symbol(&view, &symbol, &kind));
            Ok(0)
        }
        CodeAction::Deps { target, cwd } => {
            let root = code_repo_root(&cwd)?;
            let index = load_or_build_index(&root, &settings)?;
            let view = std::sync::Arc::new(index).view();
            print!("{}", ci::deps_of(&view, &target));
            Ok(0)
        }
    }
}

/// The stored index if one exists, else a fresh build (so the
/// query commands work in a repo nobody has indexed yet).
fn load_or_build_index(
    root: &Path,
    settings: &open_agent_harness::codeindex::CodeSettings,
) -> Result<open_agent_harness::codeindex::CodeIndex> {
    use open_agent_harness::codeindex as ci;
    match ci::load(root)? {
        Some(index) => Ok(index),
        None => Ok(ci::refresh(root, settings)?.0),
    }
}

fn cmd_graph(action: GraphAction) -> Result<i32> {
    let graph = Graph::open()?;
    match action {
        GraphAction::File { path } => {
            for run in graph.runs_for_file(&path) {
                println!(
                    "run {} — {} ({})",
                    run.id,
                    run.label,
                    run.attrs
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                );
            }
            Ok(0)
        }
        GraphAction::Failures { signature } => {
            for f in graph.failures_like(&signature) {
                println!(
                    "{} — {}",
                    f.id,
                    f.attrs
                        .get("signature")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                );
            }
            Ok(0)
        }
        GraphAction::Memories { task } => {
            for m in graph.memories_for(&task) {
                println!("{} — {}", m.id, m.label);
            }
            Ok(0)
        }
        GraphAction::Summary => {
            print_graph_summary(&graph);
            Ok(0)
        }
        GraphAction::Export {
            session,
            format,
            out,
        } => {
            use open_agent_harness::diagrams;
            let (nodes, edges) = match &session {
                Some(id) => {
                    let (n, e) = diagrams::run_subgraph(&graph, id);
                    if n.is_empty() {
                        eprintln!("[oah] graph export: no run '{id}' in the graph");
                        return Ok(1);
                    }
                    (n, e)
                }
                None => (graph.nodes().to_vec(), graph.edges().to_vec()),
            };
            let text = match format.as_str() {
                "mermaid" => diagrams::render_mermaid(&nodes, &edges),
                "dot" => diagrams::render_dot(&nodes, &edges),
                other => {
                    eprintln!("[oah] graph export: unknown format '{other}' (mermaid | dot)");
                    return Ok(2);
                }
            };
            match out {
                Some(path) => {
                    std::fs::write(&path, text)?;
                    println!("graph diagram written: {}", path.display());
                }
                None => print!("{text}"),
            }
            Ok(0)
        }
        GraphAction::Check => {
            let mut violations = graph.verify_invariants();
            // Memory discipline (write history, not the present):
            // graph Memory nodes citing superseded claims, and
            // dangling supersedes links in the store itself.
            match MemoryStore::open() {
                Ok(store) => {
                    violations.extend(
                        graph.superseded_memory_violations(&store.superseded_ids()),
                    );
                    violations.extend(store.audit());
                }
                Err(e) => eprintln!("[oah] graph check: could not open memory store: {e}"),
            }
            if violations.is_empty() {
                let u = ui::out();
                if u.rich {
                    println!(
                        "{} graph invariants: {}",
                        u.mark(ui::Glyph::Check, ui::Role::Success),
                        u.chip("OK", ui::Role::Success)
                    );
                } else {
                    println!("graph invariants: OK");
                }
                Ok(0)
            } else {
                let u = ui::out();
                for v in &violations {
                    if u.rich {
                        println!(
                            "{} {}",
                            u.mark(ui::Glyph::Cross, ui::Role::Danger),
                            u.paint(ui::Role::Danger, v)
                        );
                    } else {
                        println!("VIOLATION: {v}");
                    }
                }
                Ok(1)
            }
        }
    }
}

/// Release-check report (skills/release-check/SKILL.md step 6):
/// passed / failed / untested in separate sections, with the
/// "(none)" line printed so "nothing untested" is distinguishable
/// from "untested not reported".
///
/// "Untested" is precise: a check that was not executed (spawn
/// failed, exit code -1 — e.g. its command's binary is missing) or
/// that exited 0 having checked 0 items (a vacuous pass: no
/// evidence). A non-zero exit is FAILED even with 0 items checked,
/// because a non-zero exit is evidence of failure. Per-check
/// deliberate-fault canaries (names ending in
/// "(deliberate-fault canary)") are machinery checks, not
/// configured checks, and are excluded from the three sections.
fn print_release_check_report(report: &open_agent_harness::verify::VerifyReport) {
    let mut passed: Vec<&open_agent_harness::verify::CheckResult> = Vec::new();
    let mut failed: Vec<&open_agent_harness::verify::CheckResult> = Vec::new();
    let mut untested: Vec<(&open_agent_harness::verify::CheckResult, &str)> = Vec::new();
    for r in &report.results {
        if r.name.ends_with("(deliberate-fault canary)") {
            continue;
        }
        if r.exit_code == -1 {
            untested.push((r, "not executed: check command could not be started"));
        } else if r.exit_code == 0 && r.checked == 0 {
            untested.push((r, "0 items checked (vacuous pass — no evidence)"));
        } else if r.passed {
            passed.push(r);
        } else {
            failed.push(r);
        }
    }
    let u = ui::out();
    if u.rich {
        let verdict_ok = failed.is_empty() && untested.is_empty();
        println!(
            "\n{}",
            u.rule(Some(&format!(
                "release-check · {}",
                if verdict_ok { "all sections clean" } else { "problems found" }
            )))
        );
        println!(
            "  {} {}",
            u.paint(ui::Role::Bold, &format!("passed ({})", passed.len())),
            if passed.is_empty() {
                u.paint(ui::Role::Faint, "(none)")
            } else {
                String::new()
            }
        );
        for r in &passed {
            println!(
                "    {} {} {}",
                u.mark(ui::Glyph::Check, ui::Role::Success),
                r.name,
                u.paint(ui::Role::Faint, &format!("— {} item(s) checked", r.checked))
            );
        }
        println!(
            "  {} {}",
            u.paint(ui::Role::Bold, &format!("failed ({})", failed.len())),
            if failed.is_empty() {
                u.paint(ui::Role::Faint, "(none)")
            } else {
                String::new()
            }
        );
        for r in &failed {
            println!(
                "    {} {} {}",
                u.mark(ui::Glyph::Cross, ui::Role::Danger),
                r.name,
                u.paint(ui::Role::Faint, &format!("— {}", r.reason))
            );
        }
        println!(
            "  {} {}",
            u.paint(ui::Role::Bold, &format!("untested ({})", untested.len())),
            if untested.is_empty() {
                u.paint(ui::Role::Faint, "(none)")
            } else {
                String::new()
            }
        );
        for (r, why) in &untested {
            println!(
                "    {} {} {}",
                u.mark(ui::Glyph::Warn, ui::Role::Warn),
                r.name,
                u.paint(ui::Role::Faint, &format!("— {why}"))
            );
        }
        println!(
            "release-check: {}",
            u.chip(
                if verdict_ok { "PASS" } else { "FAIL" },
                if verdict_ok {
                    ui::Role::Success
                } else {
                    ui::Role::Danger
                }
            )
        );
        return;
    }
    println!(
        "release-check: {}",
        if failed.is_empty() && untested.is_empty() {
            "PASS"
        } else {
            "FAIL"
        }
    );
    println!("passed:");
    if passed.is_empty() {
        println!("  (none)");
    }
    for r in passed {
        println!("  - {} — {} item(s) checked", r.name, r.checked);
    }
    println!("failed:");
    if failed.is_empty() {
        println!("  (none)");
    }
    for r in failed {
        println!("  - {} — {}", r.name, r.reason);
    }
    println!("untested:");
    if untested.is_empty() {
        println!("  (none)");
    }
    for (r, why) in untested {
        println!("  - {} — {why}", r.name);
    }
}

/// Run the two-axis review (Standards × Spec) with two fresh
/// agents in parallel on the given provider/model (the verifier
/// role's, in orchestrate — cross-family by role resolution,
/// the same guarantee the old single review had). The axes are
/// reported side by side and recorded as separate graph
/// verdicts; they are never merged. A missing contract records
/// the Spec axis as NOT RUN — the ship gate then fails honestly
/// (see `ReviewReport::critic_passed`).
async fn run_two_axis_review(
    setup: &Setup,
    run_args: &RunArgs,
    provider: Arc<dyn Provider>,
    model: String,
    single_model: bool,
    cwd: &std::path::Path,
    contract: Option<&BuildContract>,
    build_text: &str,
) -> open_agent_harness::review::ReviewReport {
    use open_agent_harness::review as rev;
    let diff = rev::diff_text(cwd);
    let sources = rev::discover_standards(cwd, rev::lessons_dir().as_deref());
    let mk_agent = |system: &str| {
        phase_agent(
            setup,
            run_args,
            phase_registry(setup, Phase::Review),
            Phase::Review,
            system.to_string(),
            single_model,
            false,
            provider.clone(),
            model.clone(),
        )
    };
    let standards_agent = mk_agent(
        "You are the Standards axis of a two-axis review, a fresh reviewer who did not write this code. Read-only tools only.",
    );
    let standards_prompt = rev::standards_prompt(&diff, &sources, build_text);
    let mut standards_events = PrintEvents::new();
    let standards_fut = standards_agent.run(
        "review/standards",
        vec![Message::user_text(standards_prompt)],
        None,
        &mut standards_events,
    );
    let contract_md = contract.map(|c| c.to_markdown());
    let spec_fut = async {
        match &contract_md {
            Some(md) => {
                let spec_agent = mk_agent(
                    "You are the Spec axis of a two-axis review, a fresh reviewer who did not write this code. Read-only tools only.",
                );
                let prompt = rev::spec_prompt(&diff, md, build_text);
                let mut spec_events = PrintEvents::new();
                Some(
                    spec_agent
                        .run(
                            "review/spec",
                            vec![Message::user_text(prompt)],
                            None,
                            &mut spec_events,
                        )
                        .await,
                )
            }
            None => None,
        }
    };
    let (standards_out, spec_out) = tokio::join!(standards_fut, spec_fut);
    let to_report = |axis: &str,
                     out: Result<open_agent_harness::agent::RunOutcome>| {
        match out {
            Ok(out) => {
                print_outcome(&out, false, setup.agent_config.cost_budget_usd, None);
                rev::AxisReport {
                    axis: axis.to_string(),
                    verdict: rev::parse_axis_verdict(&out.final_text),
                    findings: out.final_text.clone(),
                }
            }
            Err(e) => rev::AxisReport {
                axis: axis.to_string(),
                verdict: rev::AxisVerdict::NotRun(format!("axis run failed: {e}")),
                findings: String::new(),
            },
        }
    };
    let spec = match spec_out {
        Some(out) => to_report("Spec", out),
        None => rev::AxisReport {
            axis: "Spec".to_string(),
            verdict: rev::AxisVerdict::NotRun(
                "no spec available (no build contract)".to_string(),
            ),
            findings: String::new(),
        },
    };
    let report = rev::ReviewReport {
        standards: to_report("Standards", standards_out),
        spec,
    };
    let u = ui::out();
    if u.rich {
        // Two clearly separated axis panels — reported side by
        // side, never merged (the axes' whole point).
        println!(
            "{}",
            u.rule(Some("two-axis review · axes reported separately, never merged"))
        );
        for axis in [&report.standards, &report.spec] {
            let (chip, accent) = match &axis.verdict {
                rev::AxisVerdict::Pass => (u.chip("PASS", ui::Role::Success), ui::Role::Success),
                rev::AxisVerdict::Block => {
                    (u.chip("BLOCK", ui::Role::Danger), ui::Role::Danger)
                }
                rev::AxisVerdict::NotRun(why) => (
                    u.chip(&format!("NOT RUN — {why}"), ui::Role::Warn),
                    ui::Role::Warn,
                ),
            };
            let mut body: Vec<String> = Vec::new();
            if axis.findings.trim().is_empty() {
                body.push(u.paint(ui::Role::Faint, "(no findings text)"));
            } else {
                for line in axis.findings.lines() {
                    body.extend(ui::wrap(line, u.width.saturating_sub(6)));
                }
            }
            println!(
                "{}",
                u.panel(&format!("{} axis · {}", axis.axis, chip), &body, accent)
            );
        }
    } else {
        print!("{}", report.render());
    }
    if let Ok(mut g) = open_agent_harness::graph::Graph::open() {
        let _ = rev::record_in_graph(&mut g, &report, "two-axis review");
    }
    report
}

async fn cmd_diagnose(
    symptom: String,
    check: String,
    cwd: Option<PathBuf>,
    provider: Option<String>,
    model: Option<String>,
    max_steps: Option<usize>,
) -> Result<i32> {
    use open_agent_harness::diagnose as diag;
    use open_agent_harness::looping::{preflight_check, run_check, Preflight};
    let cwd = cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    // Phase 0 — preflight: the check must be red.
    let red_output = match preflight_check(&check, &cwd) {
        Preflight::Ready(outcome) => {
            println!(
                "[oah] diagnose preflight: check is red (exit {:?}) — proceeding",
                outcome.exit_code
            );
            outcome.output_tail.clone()
        }
        Preflight::RefusePassed(_) => {
            eprintln!(
                "[oah] diagnose refused: the check already passes — the bug is absent, or this check cannot catch it. Diagnose needs a red-capable check."
            );
            return Ok(2);
        }
        Preflight::RefuseNotRun(why) => {
            eprintln!("[oah] diagnose refused: the check could not run: {why}");
            return Ok(2);
        }
    };
    let tag = diag::new_debug_tag();
    let run_args = RunArgs {
        task: Some(diag::diagnose_prompt(&symptom, &check, &tag, &red_output)),
        provider,
        model,
        base_url: None,
        spec: None,
        require_spec: false,
        max_steps,
        budget_tokens: None,
        budget_cost: None,
        session: None,
        resume: None,
        trace_out: None,
        eval: false,
        stream: false,
        approve_all: false,
        ask: false,
        cwd: Some(cwd.clone()),
        script: None,
        single_model: false,
        sandbox: None,
        scope: Vec::new(),
        plan: false,
        no_checkpoints: false,
        no_code_index: false,
        until_done: false,
        lean: false,
                standard: false,
        bash_only: false,
        scratchpad: false,
        tool_index: false,
        self_manage: false,
    };
    let setup = setup(&run_args, false).await?;
    let agent = make_agent(&setup, &run_args);
    let mut events = PrintEvents::new();
    let outcome = agent
        .run(
            "diagnose",
            vec![Message::user_text(run_args.task.clone().unwrap_or_default())],
            None,
            &mut events,
        )
        .await?;
    print_outcome(&outcome, events.streamed, setup.agent_config.cost_budget_usd, None);
    let text = outcome.final_text.clone();

    // Harness-side verification — the agent's word is not proof.
    let hypotheses = diag::parse_hypotheses(&text);
    let winning_id = diag::parse_winning(&text);
    let winning = hypotheses.iter().find(|h| Some(&h.id) == winning_id.as_ref());
    println!("\n[oah] diagnose report");
    println!("  hypotheses recorded: {}", hypotheses.len());
    for h in &hypotheses {
        let mark = if Some(&h.id) == winning_id.as_ref() { " ← winning" } else { "" };
        println!("    {}: {}{}", h.id, h.statement, mark);
        if h.prediction.is_empty() {
            println!("      (no falsifiable prediction stated)");
        }
    }
    if text.contains("NO CORRECT SEAM") {
        println!("  HEADLINE: no correct seam for a regression test — the seam is the finding");
    }
    let post = run_check(&check, &cwd);
    let check_passed = matches!(&post, Ok(o) if o.passed);
    match &post {
        Ok(o) => println!(
            "  check after fix: {} (exit {:?})",
            if o.passed { "PASS" } else { "STILL FAILING" },
            o.exit_code
        ),
        Err(e) => println!("  check after fix: COULD NOT RUN — {e}"),
    }
    let leftovers = diag::tag_leftovers(&cwd, &tag);
    if leftovers.is_empty() {
        println!("  cleanup: no [{tag}] instrumentation left in the tree");
    } else {
        println!(
            "  cleanup: [{tag}] STILL PRESENT in: {}",
            leftovers.join(", ")
        );
    }
    // Graph + lesson: hypotheses hang off the Failure; the
    // winning hypothesis becomes a lesson candidate (a second,
    // independent diagnosis of the same symptom promotes it).
    if let Ok(mut g) = open_agent_harness::graph::Graph::open() {
        match diag::record_in_graph(&mut g, &symptom, &check, &hypotheses, winning_id.as_deref()) {
            Ok(fid) => println!("  graph: failure {fid} with {} hypothesis node(s)", hypotheses.len()),
            Err(e) => println!("  graph: recording failed: {e}"),
        }
    }
    if check_passed {
        if let Some(h) = winning {
            let lesson_text = format!(
                "Diagnosis of '{symptom}': root cause ({}) — {}. Check: {check}",
                h.id, h.statement
            );
            if let Ok(mut store) = open_agent_harness::lessons::LessonStore::open() {
                let key = symptom.clone();
                match store.confirm_candidate("diagnosis", &key, &format!("diagnose:{}", outcome.trace.trace_id)) {
                    Ok(Some(_)) => println!("  lesson: an earlier candidate for this symptom is now ESTABLISHED"),
                    _ => {
                        let _ = store.add_candidate(
                            "diagnosis",
                            &key,
                            &lesson_text,
                            &format!("diagnose:{}", outcome.trace.trace_id),
                            "diagnose run",
                        );
                        println!("  lesson: winning hypothesis recorded as a candidate");
                    }
                }
            }
        }
        println!("  commit message (diagnose does not commit): {}", diag::commit_message(&symptom, winning));
    }
    Ok(if check_passed && leftovers.is_empty() { 0 } else { 1 })
}

/// The surgical scope report for `oah verify` / orchestrate:
/// ownership comes from the contract's ownership entries plus
/// any extra `--owned` entries; `None` when no ownership was
/// declared (scope was never declared, so it is not measured —
/// the report says so rather than inventing a verdict).
fn surgical_scope(
    cwd: &std::path::Path,
    contract: Option<&BuildContract>,
    extra_owned: &[String],
) -> Option<open_agent_harness::surgical::ScopeReport> {
    let mut owned: Vec<String> = Vec::new();
    if let Some(c) = contract {
        owned.extend(c.ownership.iter().map(|(f, _)| f.clone()));
    }
    owned.extend(extra_owned.iter().cloned());
    if owned.is_empty() {
        return None;
    }
    let changed = open_agent_harness::surgical::changed_files(cwd);
    Some(open_agent_harness::surgical::partition(&changed, &owned))
}

fn print_scope_report(report: &open_agent_harness::surgical::ScopeReport) {
    let u = ui::out();
    if u.rich {
        // Color-coded partition counts: in-scope green,
        // incidental dim, out-of-scope red.
        println!(
            "{} {} {} {} {} {}",
            u.paint(ui::Role::Bold, "surgical scope"),
            u.paint(
                ui::Role::Success,
                &format!(
                    "{} {} in-scope",
                    u.glyph(ui::Glyph::Check),
                    report.in_scope.len()
                )
            ),
            u.paint(ui::Role::Faint, "·"),
            u.paint(
                ui::Role::Dim,
                &format!("{} incidental", report.incidental.len())
            ),
            u.paint(ui::Role::Faint, "·"),
            u.paint(
                if report.out_of_scope.is_empty() {
                    ui::Role::Dim
                } else {
                    ui::Role::Danger
                },
                &format!(
                    "{} {} out-of-scope",
                    u.glyph(ui::Glyph::Cross),
                    report.out_of_scope.len()
                )
            )
        );
        for f in &report.incidental {
            println!(
                "  {} {}",
                u.paint(ui::Role::Faint, "incidental:"),
                u.paint(ui::Role::Dim, f)
            );
        }
        for f in &report.out_of_scope {
            println!(
                "  {} {}",
                u.paint(ui::Role::Danger, "out-of-scope:"),
                u.paint(ui::Role::Danger, f)
            );
        }
        if !report.out_of_scope.is_empty() {
            println!(
                "  {}",
                u.paint(
                    ui::Role::Warn,
                    "(out-of-scope changes trace to no declared ownership — widen the contract or revert them)"
                )
            );
        }
        return;
    }
    println!("surgical scope: {}", report.summary());
    for f in &report.incidental {
        println!("  incidental: {f}");
    }
    for f in &report.out_of_scope {
        println!("  out-of-scope: {f}");
    }
    if !report.out_of_scope.is_empty() {
        println!(
            "  (out-of-scope changes trace to no declared ownership — widen the contract or revert them)"
        );
    }
}

async fn cmd_verify(
    revert_test: bool,
    cwd: Option<PathBuf>,
    release_check: bool,
    contract_path: Option<PathBuf>,
    owned: Option<String>,
    review: bool,
) -> Result<i32> {
    let cfg = open_agent_harness::config::load()?;
    let cwd = cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    if cfg.checks.is_empty() {
        println!(
            "no checks configured. Add [[checks]] entries to oah.toml, e.g.\n\n[[checks]]\nname = \"tests\"\ncommand = \"cargo test\"\nmin_checked = 1"
        );
        return Ok(1);
    }
    let vu = ui::out();
    if revert_test {
        let report = open_agent_harness::verify::revert_test(&cfg.checks, &cwd)?;
        if vu.rich {
            let row = |r: &open_agent_harness::verify::CheckResult| {
                println!(
                    "  {} {} {}",
                    if r.passed {
                        vu.chip("pass", ui::Role::Success)
                    } else {
                        vu.chip("FAIL", ui::Role::Danger)
                    },
                    r.name,
                    vu.paint(ui::Role::Faint, &format!("— {}", r.reason))
                );
            };
            println!(
                "{}",
                vu.rule(Some(&format!("revert test · method: {}", report.method)))
            );
            println!(
                "baseline: {}",
                vu.chip(
                    if report.baseline_passed { "pass" } else { "FAIL" },
                    if report.baseline_passed {
                        ui::Role::Success
                    } else {
                        ui::Role::Danger
                    }
                )
            );
            for r in &report.baseline {
                row(r);
            }
            println!(
                "reverted tree: {}",
                if report.reverted_any_failed {
                    "at least one check failed (good)"
                } else {
                    "all checks passed (bad)"
                }
            );
            for r in &report.reverted {
                row(r);
            }
            for n in &report.notes {
                println!(
                    "{} {}",
                    vu.mark(ui::Glyph::Info, ui::Role::Info),
                    vu.paint(ui::Role::Dim, n)
                );
            }
            println!(
                "{}",
                vu.panel(
                    "revert test",
                    &[format!(
                        "{} {}",
                        if report.passed {
                            vu.mark(ui::Glyph::Check, ui::Role::Success)
                        } else {
                            vu.mark(ui::Glyph::Cross, ui::Role::Danger)
                        },
                        vu.paint(
                            ui::Role::Bold,
                            if report.passed { "PASS" } else { "FAIL" }
                        )
                    )],
                    if report.passed {
                        ui::Role::Success
                    } else {
                        ui::Role::Danger
                    }
                )
            );
        } else {
            println!("revert test (method: {})", report.method);
            println!("baseline: {}", if report.baseline_passed { "pass" } else { "FAIL" });
            for r in &report.baseline {
                println!("  [{}] {} — {}", if r.passed { "pass" } else { "FAIL" }, r.name, r.reason);
            }
            println!("reverted tree: {}", if report.reverted_any_failed { "at least one check failed (good)" } else { "all checks passed (bad)" });
            for r in &report.reverted {
                println!("  [{}] {} — {}", if r.passed { "pass" } else { "fail" }, r.name, r.reason);
            }
            for n in &report.notes {
                println!("note: {n}");
            }
            println!("revert test: {}", if report.passed { "PASS" } else { "FAIL" });
        }
        // Record both runs in the graph so the revert kill is visible
        // as checks justifying the verdict.
        record_verify_in_graph(&report.baseline, "revert-test/baseline");
        record_verify_in_graph(&report.reverted, "revert-test/reverted");
        return Ok(if report.passed { 0 } else { 1 });
    }
    let report = open_agent_harness::verify::verify(&cfg.checks, &cwd)?;
    if vu.rich {
        println!(
            "{} canary self-test: ok {}",
            vu.mark(ui::Glyph::Check, ui::Role::Success),
            vu.paint(
                ui::Role::Faint,
                "(the machinery correctly fails bad checks)"
            )
        );
        for r in &report.results {
            println!(
                "  {} {} {}",
                if r.passed {
                    vu.chip("pass", ui::Role::Success)
                } else {
                    vu.chip("FAIL", ui::Role::Danger)
                },
                r.name,
                vu.paint(ui::Role::Faint, &format!("— {}", r.reason))
            );
        }
    } else {
        println!("canary self-test: ok (the machinery correctly fails bad checks)");
        for r in &report.results {
            println!(
                "[{}] {} — {}",
                if r.passed { "pass" } else { "FAIL" },
                r.name,
                r.reason
            );
        }
        println!("verify: {}", if report.passed { "PASS" } else { "FAIL" });
    }
    // Surgical scope: only measured when ownership was declared
    // (--contract / --owned). [verify] surgical = "fail" makes
    // out-of-scope changes fail the run.
    let contract = match &contract_path {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading contract {}", path.display()))?;
            Some(BuildContract::parse(&text)?)
        }
        None => None,
    };
    let extra_owned: Vec<String> = owned
        .as_deref()
        .map(|s| {
            s.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let scope = surgical_scope(&cwd, contract.as_ref(), &extra_owned);
    if let Some(scope) = &scope {
        print_scope_report(scope);
    }
    record_verify_in_graph_scoped(&report.results, "verify", scope.as_ref());
    if release_check {
        print_release_check_report(&report);
    }
    let surgical_failed = match (&scope, cfg.verify.as_ref().map(|v| v.surgical_mode())) {
        (Some(scope), Some(Ok(open_agent_harness::surgical::SurgicalMode::Fail))) => {
            !scope.out_of_scope.is_empty()
        }
        (Some(_), Some(Err(e))) => return Err(e),
        _ => false,
    };
    if surgical_failed {
        if vu.rich {
            println!(
                "{} {}",
                vu.mark(ui::Glyph::Cross, ui::Role::Danger),
                vu.paint(
                    ui::Role::Danger,
                    "surgical gate: out-of-scope changes present"
                )
            );
        } else {
            println!("verify: FAIL (surgical gate: out-of-scope changes present)");
        }
    }
    // Two-axis review, when asked: Standards × Spec over the
    // diff. Exit 1 only on a BLOCK verdict; an axis that did
    // not run is reported honestly and does not by itself fail
    // verify (the ship gate in orchestrate is stricter).
    let mut review_blocked = false;
    if review {
        let run_args = RunArgs {
            task: Some("verify --review".to_string()),
            provider: None,
            model: None,
            base_url: None,
            spec: None,
            require_spec: false,
            max_steps: None,
            budget_tokens: None,
            budget_cost: None,
            session: None,
            resume: None,
            trace_out: None,
            eval: false,
            stream: false,
            approve_all: false,
            ask: false,
            cwd: Some(cwd.clone()),
            script: None,
            single_model: false,
            sandbox: None,
            scope: Vec::new(),
            plan: false,
            no_checkpoints: false,
            no_code_index: false,
            until_done: false,
            lean: false,
                standard: false,
            bash_only: false,
            scratchpad: false,
            tool_index: false,
        self_manage: false,
        };
        let setup = setup(&run_args, false).await?;
        let report = run_two_axis_review(
            &setup,
            &run_args,
            setup.provider.clone(),
            setup.model.clone(),
            false,
            &cwd,
            contract.as_ref(),
            "",
        )
        .await;
        review_blocked = report.any_block();
        if review_blocked {
            if vu.rich {
                println!(
                    "{} {}",
                    vu.mark(ui::Glyph::Cross, ui::Role::Danger),
                    vu.paint(ui::Role::Danger, "two-axis review: an axis blocked")
                );
            } else {
                println!("verify: FAIL (two-axis review: an axis blocked)");
            }
        }
    }
    if vu.rich {
        let all_ok = report.passed && !surgical_failed && !review_blocked;
        println!(
            "{}",
            vu.panel(
                "verify",
                &[format!(
                    "{} {}",
                    if all_ok {
                        vu.mark(ui::Glyph::Check, ui::Role::Success)
                    } else {
                        vu.mark(ui::Glyph::Cross, ui::Role::Danger)
                    },
                    vu.paint(ui::Role::Bold, if all_ok { "PASS" } else { "FAIL" })
                )],
                if all_ok {
                    ui::Role::Success
                } else {
                    ui::Role::Danger
                }
            )
        );
    }
    Ok(if report.passed && !surgical_failed && !review_blocked {
        0
    } else {
        1
    })
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    ui::init(cli.no_color);
    let result: Result<i32> = match cli.command {
        Command::Run(args) => cmd_run(args, false).await,
        Command::Loop(args) => cmd_loop(args).await,
        Command::Auto(args) => cmd_auto(args).await,
        Command::Chat(args) => cmd_run(args, true).await,
        Command::Route { task } => cmd_route(&task),
        Command::Auth { action } => cmd_auth(action).await.map(|_| 0),
        Command::Doctor => cmd_doctor().map(|_| 0),
        Command::Diagnose {
            symptom,
            check,
            cwd,
            provider,
            model,
            max_steps,
        } => cmd_diagnose(symptom, check, cwd, provider, model, max_steps).await,
        Command::Verify {
            revert_test,
            cwd,
            release_check,
            contract,
            owned,
            review,
        } => cmd_verify(revert_test, cwd, release_check, contract, owned, review).await,
        Command::Memory { action } => cmd_memory(action),
        Command::Graph { action } => cmd_graph(action),
        Command::Code { action } => cmd_code(action),
        Command::Artifacts { action } => cmd_artifacts(action),
        Command::Sessions { action } => cmd_sessions(action).await,
        Command::Issues { limit } => cmd_issues(limit),
        Command::Rewind {
            session,
            list,
            checkpoint,
        } => cmd_rewind(session, list, checkpoint),
        Command::Stats { days } => cmd_stats(days),
        Command::Models { provider } => cmd_models(provider).map(|_| 0),
        Command::Orchestrate(args) => cmd_orchestrate(args).await,
        Command::Init => cmd_init().map(|_| 0),
        Command::Mcp { action } => match action {
            McpAction::Serve => open_agent_harness::tools::mcp_server::serve_stdio()
                .await
                .map(|_| 0),
        },
        Command::Skills { action } => match action {
            SkillsAction::List => cmd_skills_list(),
            SkillsAction::Lint => cmd_skills_lint(),
        },
        Command::AuditFiles {
            cwd,
            write_lock,
            verify_lock,
        } => cmd_audit_files(cwd, write_lock, verify_lock),
        Command::Map { action } => cmd_map(action),
        Command::Discover { import } => cmd_discover(import),
        Command::Learn {
            candidates,
            apply,
            command,
        } => cmd_learn(candidates, apply, command),
        Command::Agents {
            session,
            clean,
            provision,
        } => cmd_agents(session, clean, provision),
        Command::Ui { action } => match action {
            UiAction::Preview => cmd_ui_preview(),
        },
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            let u = ui::err();
            if u.rich {
                let chain = auth::error_chain(&e);
                let body = ui::wrap(&chain, u.width.saturating_sub(6));
                eprintln!("{}", u.panel("error", &body, ui::Role::Danger));
            } else {
                eprintln!("error: {}", auth::error_chain(&e));
            }
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn gate_key_decision_only_y_allows() {
        use ui::PromptKey;
        assert_eq!(gate_key_decision(PromptKey::Char(b'y')), Some(Approval::Allow));
        assert_eq!(gate_key_decision(PromptKey::Char(b'Y')), Some(Approval::Allow));
        // The deny side of the contract: n, Enter, Ctrl+C
        // (0x03), Ctrl+D (0x04), and any other character key.
        for b in [b'n', b'N', b'\r', b'\n', 0x03, 0x04, b'x', b' '] {
            assert_eq!(
                gate_key_decision(PromptKey::Char(b)),
                Some(Approval::Deny(DenialReason::Declined)),
                "byte {b:#04x} must deny as a decline"
            );
        }
        assert_eq!(
            gate_key_decision(PromptKey::Esc),
            Some(Approval::Deny(DenialReason::Declined))
        );
        // End of input denies as a closed channel, never as a
        // human decline — and never as an approval.
        assert_eq!(
            gate_key_decision(PromptKey::Eof),
            Some(Approval::Deny(DenialReason::InputClosed))
        );
        // Arrow keys and friends are sequences, not decisions.
        assert_eq!(gate_key_decision(PromptKey::Sequence), None);
    }

    #[test]
    fn approval_line_read_fails_closed_with_its_reason() {
        // Only an explicit yes allows.
        assert_eq!(approval_from_line_read(Ok(2), "y\n"), Approval::Allow);
        assert_eq!(approval_from_line_read(Ok(4), "Yes\n"), Approval::Allow);
        // Any other line, bare Enter included, is a decline.
        for line in ["n\n", "\n", "maybe\n"] {
            assert_eq!(
                approval_from_line_read(Ok(line.len()), line),
                Approval::Deny(DenialReason::Declined),
                "{line:?} must deny as a decline"
            );
        }
        // Closed input (EOF) and a read error deny too, each
        // recorded as the channel failure it is.
        assert_eq!(
            approval_from_line_read(Ok(0), ""),
            Approval::Deny(DenialReason::InputClosed)
        );
        assert_eq!(
            approval_from_line_read(
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed")),
                ""
            ),
            Approval::Deny(DenialReason::InputError)
        );
    }

    #[test]
    fn extract_code_splits_combined_code_state() {
        // The form Anthropic's callback page shows — the state half
        // must survive extraction; the exchange needs it.
        let (code, state) = extract_code("ABC123#STATE42");
        assert_eq!(code, "ABC123");
        assert_eq!(state.as_deref(), Some("STATE42"));
    }

    #[test]
    fn extract_code_bare_code_has_no_state() {
        let (code, state) = extract_code("ABC123");
        assert_eq!(code, "ABC123");
        assert_eq!(state, None);
    }

    #[test]
    fn extract_code_from_full_redirect_url() {
        let (code, state) = extract_code(
            "https://console.anthropic.com/oauth/code/callback?code=ABC123&state=STATE42",
        );
        assert_eq!(code, "ABC123");
        assert_eq!(state.as_deref(), Some("STATE42"));
    }

    #[test]
    fn extract_code_url_without_state_param() {
        let (code, state) = extract_code("https://example.com/callback?code=ABC123");
        assert_eq!(code, "ABC123");
        assert_eq!(state, None);
    }

    #[test]
    fn extract_code_empty_state_suffix_is_none() {
        let (code, state) = extract_code("ABC123#");
        assert_eq!(code, "ABC123");
        assert_eq!(state, None);
    }

    #[test]
    fn resolve_exchange_state_accepts_match_and_bare_code() {
        assert_eq!(resolve_exchange_state("GEN", None).unwrap(), "GEN");
        assert_eq!(resolve_exchange_state("GEN", Some("GEN")).unwrap(), "GEN");
    }

    #[test]
    fn resolve_exchange_state_rejects_stale_code() {
        // A code#state from an earlier attempt must fail here, with
        // the explanation, before any exchange request is made.
        let err = resolve_exchange_state("GEN", Some("OTHER")).unwrap_err();
        assert!(
            err.to_string().contains("different login attempt"),
            "err: {err}"
        );
    }
}
