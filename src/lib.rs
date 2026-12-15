//! OpenAgentHarness — a Rust agent harness for every major LLM.
//!
//! Library layout:
//! - [`types`] — the canonical conversation model.
//! - [`spec`] — the provider catalogue (ids, endpoints, families).
//! - [`auth`] — the credential-resolution chain, credential store,
//!   and OAuth PKCE flows.
//! - [`cloud`] — AWS credential chain + SigV4, Azure Entra ID,
//!   Google ADC.
//! - [`provider`] / [`providers`] — the unified provider trait and
//!   the wire-format adapters (Anthropic, OpenAI Chat + Responses,
//!   Gemini, Cohere, Bedrock Converse, plus a scripted fake).
//! - [`tools`] — bash/read/write/edit/grep/glob/ls with result
//!   budgets and the human-only gate; `tools::mcp` is the stdio MCP
//!   client and `tools::mcp_server` serves the built-ins over stdio.
//! - [`agent`] — the loop: attempt limits, circuit breaker, budgets,
//!   compaction, subagents, spec gate, cross-family critic.
//! - [`orchestrator`] — planner/executor/verifier roles, the build
//!   contract, swarm plans, phase gates, tool policy, checkpoints.
//! - [`economics`] — per-step spend ledger, the dollars-per-task
//!   mechanical gate, delegation log, spend-limit observability.
//! - [`memory`] — JSONL memory store, token-overlap recall.
//! - [`graph`] — JSONL knowledge graph (Agent Graph paper schema).
//! - [`eval`] — auto-evals: grade a trace with `oae replay`.
//! - [`session`] — JSONL session persistence.
//! - [`paths`] — base-directory resolution shared by every
//!   store: absolute XDG variables honored on all platforms,
//!   `dirs` platform defaults otherwise.
//! - [`trace`] — OpenAgentEval-compatible trace export.
//! - [`verify`] — honest checks, canary self-test, revert test.
//! - [`skills`] — the general skills system: `SKILL.md` discovery,
//!   the cheap system-prompt listing, the on-demand `skill` tool.
//! - [`agentfiles`] — `oah audit-files`: deterministic audit of
//!   agent context files (`CLAUDE.md` / `AGENTS.md` / …) for
//!   bloat past the lean line budget, lint/generic leakage,
//!   duplicated lines, and inlined skill procedures (advisory),
//!   plus a SHA-256 lock (`.oah/agent-files.lock`) that pins
//!   the files' bytes and verifies them offline as a gate.
//! - [`hooks`] — lifecycle events + user shell hooks: every event
//!   lands in the trace; `pre_tool` exit 2 denies a tool call.
//! - [`humanwait`] — waiting for a human: classification of
//!   bash failures that are really an out-of-band human action
//!   (an interactive sign-in), the chat pause panel contract,
//!   and the `waiting_human` run status. See
//!   docs/HUMAN-WAITS.md.
//! - [`looping`] — `oah loop`: run-check-act cycles (one agent
//!   run per cycle, a shell check after each, the failing output
//!   fed into the next cycle), with one budget across cycles and
//!   an honest stop taxonomy — including stopping at the
//!   human-only gate instead of retrying around it.
//! - [`autonomous`] — `oah auto`: completion-driven runs (plan a
//!   task graph, parallel worker subagents over the frontier,
//!   bounded retries + replans, evidence-based verification)
//!   that stop only on verified completion, a genuine human
//!   block, or a configured cap. See `docs/AUTONOMOUS.md`.
//! - [`router`] — the auto-decision layer: deterministic task
//!   classification + catalogue scoring picks the model when
//!   `[models] mode = "router"`; every pick is recorded.
//! - [`team`] — agent teams: named agents running concurrently in
//!   a session, with mailboxes (note / ask / follow-up / stop), a
//!   shared blackboard, and a task board. Off unless `[team]
//!   enabled = true`.
//! - [`worktree`] — per-agent git worktree isolation for team
//!   agents (`oah-team/<name>` branches), with status accounting
//!   and refuse-dirty cleanup.
//! - [`ui`] — the terminal presentation layer: theme, glyphs,
//!   ANSI-aware layout (panels, tables, trees), the stderr
//!   spinner + step log. Rich only on a TTY; piped output stays
//!   byte-for-byte the legacy plain rendering.
//! - [`http`] — the one shared `reqwest::Client` construction
//!   point: TLS trust is webpki roots ∪ the OS native root store,
//!   so SSO / corporate-proxy machines can complete handshakes.
//! - [`codeindex`] — the built-in code index: tree-sitter
//!   extraction (symbols, references, imports, HTTP surface)
//!   over the working repo, incremental refresh by content
//!   hash, a PageRank-ranked budgeted map, and the
//!   code_map / code_search / code_deps tools. See
//!   docs/CODE-INDEX.md.
//! - [`config`] — `oah.toml`.
//! - [`eval`] — auto-evals: grade a run's trace with OpenAgentEval.
//! - [`pricing`] — the model price table (unknown stays unknown).
//! - [`memory`] — JSONL memory store: episodic records of finished
//!   runs, token-overlap recall before planning.
//! - [`graph`] — JSONL knowledge graph (Agent Graph paper schema):
//!   deterministic trace extraction + the three invariants.

pub mod agent;
pub mod agentfiles;
pub mod artifacts;
pub mod autonomous;
pub mod checkpoints;
pub mod auth;
pub mod cloud;
pub mod codeindex;
pub mod config;
pub mod discover;
pub mod economics;
pub mod eval;
pub mod graph;
pub mod hooks;
pub mod http;
pub mod humanwait;
pub mod lean;
pub mod lessons;
pub mod looping;
pub mod memory;
pub mod orchestrator;
pub mod outcomes;
pub mod paths;
pub mod pricing;
pub mod provider;
pub mod providers;
pub mod router;
pub mod sandbox;
pub mod scratchpad;
pub mod selfcontext;
pub mod session;
pub mod diagnose;
pub mod diagrams;
pub mod grill;
pub mod map;
pub mod review;
pub mod wizard;
pub mod skills;
pub mod spec;
pub mod stats;
pub mod surgical;
pub mod team;
pub mod tools;
pub mod toolindex;
pub mod trace;
pub mod types;
pub mod ui;
pub mod verify;
pub mod worktree;
