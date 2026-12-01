# Unified loop for OpenAgentHarness — orchestrator idea, applied to the harness

Source of the ask: user message 2026-12-01 15:49 UTC (10:49 ET):
"Use the idea for our harness project tools / Loop engineering tools
selection token economics code mode mcp system / One / Model use out of
the box tracing auto evals memory knowledge graph one project for all"

Source of the idea: Varun Mohan's orchestrator prompt (Antigravity,
Neon planner + Hydrogen executor, /swarm, verifier agents), already
verified and adapted for Claude Code in
`claude-agent-team/plans/orchestrator-prompt-claude-code.md`
(commit `78f3c18`, 2026-12-01). This doc applies the same discipline
*inside* the harness itself, instead of as a prompt pasted on top of it.

Status of this doc: design only. No code changed, no behaviour changed.
It is the build plan the main agent can work from, in phases, with the
decisions only the user can make listed at the end.

## What the harness already has (checked in the repo, 2026-12-01)

- Loop: `src/agent.rs` — `AgentConfig` with `max_steps: 50`,
  `max_consecutive_errors: 3`, `max_same_failure: 3` (same-failure
  circuit breaker), token and cost budgets checked *before* the next
  tool runs, `AgentStop` reasons recorded in session + trace.
  Subagents: 100k context cap vs parent 200k, depth limit 1.
  Compaction: extractive, at 0.8 of the context cap, keeping 6 recent
  messages (`compact_messages`, `src/agent.rs:603`).
- Tools: `src/tools.rs` — `ToolRegistry` with bash / read / write /
  edit / grep / glob / ls, plus a human-only approval gate
  (`default_human_only()`: git push/merge, rm -rf, terraform destroy,
  kubectl delete, drop table, …). Denials return as tool errors and
  are recorded in the trace.
- Token economics: `src/pricing.rs` — `cost_for()` per 1M tokens;
  unknown model price returns `None`, never $0. Budgets live in
  `AgentConfig` (`token_budget`, `cost_budget_usd`).
- Tracing: `src/trace.rs` — OpenAgentEval canonical trace format,
  spans with tokens in/out, cost, latency, error. Export proven
  end-to-end (oae replay graded an oah trace: 100% resolved, 1/1).
- Verification ("code mode" core): `src/verify.rs` — `oah verify`
  with honest checks (a check must report `checked: N`; a 0-exit
  below the minimum is a vacuous-pass failure), a canary self-test,
  and `oah verify --revert-test` (baseline must pass, revert the
  change, at least one check must fail).
- Critic: `src/agent.rs` — optional second-model review at end of run,
  advisory or blocking on `VERDICT: BLOCK`; `validate_critic` refuses
  startup when builder and critic are the same model family.
- Sessions: `src/session.rs` — JSONL sessions + resume.
- Providers/auth: 18 catalogue entries over 5 wire formats
  (`src/spec.rs`, `src/providers/`), auth chain config → env → 0600
  store, OAuth + PKCE, AWS SigV4, Azure Entra, Google ADC.
- Tests: 44 passing (35 unit + 9 integration vs mock HTTP servers),
  HEAD `b557423`.

## What the harness does NOT have yet (checked, 2026-12-01)

- No MCP code at all: `grep -ri mcp src/ README.md Cargo.toml`
  returns nothing. `src/tools/`, `src/agent/`, `src/auth/` are empty
  directories — the intended homes for this work.
- No memory store and no knowledge graph: `grep -ri "memory|knowledge
  graph" src/` returns nothing. Memory today is only JSONL sessions +
  extractive compaction.
- No planner / executor / verifier role split inside the loop: one
  loop + one end-of-run critic hook. No shared plan / message board,
  no checkpoint before compaction, no phase gates.
- No per-step cost display and no dollars-per-task gate (the Dec 1
  agent-ecosystem scan adoption point: "dollars-per-task mechanical
  gate" — not yet in the harness).
- No out-of-the-box model: no default model, no keys on this machine,
  only the scripted fake provider for tests. Real model calls are an
  open gap.
- No auto-eval after a run: trace export exists, but nothing runs
  `oae` grading automatically, and no judge is wired into `oah run`.

## Mapping: each ask → what exists → what to build

### 1. Loop engineering
- Keep: budgets, circuit breaker, compaction, subagents, critic.
- Add: three roles in the loop, not one loop + one critic.
  Planner (strong model) writes the build contract — result, inputs,
  constraints, one owner per file, proof (commands + acceptance
  cases) — into a shared plan file before any executor runs.
  Executor(s) (cheaper model, one per independent track, via the
  existing subagent mechanism) own files and post results to the
  shared plan. Verifier (different model family, fresh context, per
  the cross-family critic rule) runs `oah verify` + the release-check
  discipline and blocks on failure. This is the orchestrator prompt's
  /swarm + verifier, implemented as roles over the existing loop.
- Add: checkpoint before every compaction (write plan + open
  decisions to the session file first), and a stop reason for
  "plan invalidated by evidence" so the planner re-plans instead of
  looping on a stale plan.

### 2. Tool selection
- Keep: `ToolRegistry::defs()` / `execute()`, human-only gate.
- Add: phase-scoped tool sets — plan phase gets read/grep/glob/ls
  only; build phase adds write/edit/bash; no phase gets push/deploy
  except through the human-only gate. Selection is recorded as a
  trace span (which tools were offered, which were chosen, why) so
  tool-choice itself becomes gradable.
- Add: MCP client (`src/tools/mcp.rs`, the empty `src/tools/` dir is
  the home). stdio MCP servers first; discovered MCP tools register
  as `ToolDef`s through the same registry, so the human-only gate and
  budgets apply to them with no second path. One MCP server at a
  time to start — the user picks which (see decisions).

### 3. Token economics
- Keep: `pricing.rs`, budgets enforced before tool calls.
- Add: live per-step accounting in the trace (tokens, $,
  cache-read split — the pricing table already splits cache reads)
  and a printed `$ spent / $ budget` line at every step boundary.
- Add: dollars-per-task mechanical gate — a run stops (not warns)
  when projected cost for the next step would exceed the remaining
  budget, using the cheapest known price for the executor model.
  Model routing follows cost: planner = strong/expensive,
  executor = cheap, verifier = different family, each priced from
  `pricing.rs`; unknown price = run refuses to start in
  cost-capped mode, instead of silently spending.
- Add: `oah run --budget-usd X --budget-tokens N` as the one-line
  form of the existing `AgentConfig` budgets.

### 4. Code mode
- Keep: spec gate (`spec.rs`, `require_spec`), `oah verify`,
  revert test, honest checks.
- Add: phase gates as loop states — spec → plan → build → test →
  review → ship — already defined in the claude-agent-team
  automate-anything prompt; implement them as `AgentStop` /
  state transitions in `agent.rs`, so a run cannot reach "ship"
  (or any human-only action) without the verify + critic steps
  passing. "Run the real app, exercise the real flow" from the
  orchestrator prompt becomes a check type in `verify.rs`
  (a check that runs the built binary / app and reports what it
  observed), not a prompt instruction.

### 5. MCP system
- See §2. Design constraint: MCP tools are second-class in no way —
  same registry, same gate, same budgets, same trace spans. An MCP
  tool that bypassed the human-only list would defeat the harness's
  headline gap closure, so discovery must fail closed: a server
  that cannot be described is not registered.

### 6. One model, out of the box
- The tension, stated plainly: the harness's cross-family critic
  rule and the planner/executor split assume *more* than one model,
  while "one model out of the box" asks for exactly one with zero
  setup. Both can hold if the default is layered:
  - Layer 0 (out of the box, no key): the scripted fake provider
    as the demo default, so `oah run` works on a fresh clone and
    the loop, tools, tracing and evals can be exercised with no
    account. It must be labelled demo, never mistaken for a real
    model call.
  - Layer 1 (one real model, one key): a single default real model
    chosen by the user, used for planner + executor + verifier,
    with the critic downgraded to advisory and flagged in the trace
    as same-family / non-independent. The cross-family rule stays
    the default for multi-model configs; single-model mode is an
    explicit, visible opt-in (`--single-model`), not a silent
    weakening.
  - Candidates already in the catalogue: the Muse model via the
    Meta Model API (a real path exists — pending update already
    queued for delivery 2026-12-01 — needs only his API key via the
    secure flow, never in chat), or a local Ollama model (no key,
    price unknown → cost Unknown, never $0). The user picks one.
- "Out of the box" also means: `oah init` writes a working
  `oah.toml` with the default model, budgets, human-only list and
  one MCP server slot, so the first run needs no hand-written config.

### 7. Tracing
- Keep: `trace.rs` + OpenAgentEval export.
- Add: spans for the new pieces — plan span, tool-selection span,
  compaction checkpoint span, MCP call span, eval span, memory/KG
  read + write spans — so the whole unified loop is visible in one
  trace and gradable by `oae`.

### 8. Auto evals
- Keep: trace export + proven `oae` replay.
- Add: `oah run --eval` — after the run finishes, grade its own
  trace with OpenAgentEval (judge registry, versioned) and append
  the score to the run outcome; a run that fails its eval is
  reported as failed, not completed. The revert test counts as an
  eval: a change whose checks pass without the change fails the run.
  No new eval framework — reuse the one already built
  (github.com/Sangeeth-Talluri/open-agent-eval).

### 9. Memory + knowledge graph
- Keep: JSONL sessions + resume, extractive compaction.
- Add: a memory layer on top of sessions, designed from his own
  Paper 1, "The Agent Graph" (completed 2026-11-30,
  `~/workspace/agent-graph-paper/final/` — 32 verified references,
  evidence from the three systems' recorded results): the graph is
  the agent's state. Nodes: files, decisions, checks, tools, runs.
  Edges: a decision *depends on* a file, a check *verifies* a
  decision, a run *used* a tool. Stored as JSONL first (same format
  as sessions, no new dependency), SQLite later if queries get slow.
- Behaviour: before planning, the loop queries the graph for the
  task's files/decisions/checks and puts the shortlist in context;
  after verify, it writes the new decisions + check outcomes back.
  Compaction then summarises *from* the graph, so a compacted
  session can still answer "why did we choose this?" — that is the
  gap extractive compaction alone cannot close.
- Do not invent a second graph schema: reuse the paper's node/edge
  types, and say in the code where each type comes from.

### 10. One project for all
- Scope decision, not a code change: the four repos stay separate
  (OpenAgentEval evaluates, OpenScrapeAgent gathers,
  OpenSoftwareFactory builds, OpenAgentHarness runs), and the
  harness becomes the one *runtime* that uses all of them — it
  already exports traces `oae` can grade, and the factory's eval
  layer already wires `oae` in. "One project for all" = one binary
  (`oah`) that runs the loop, tools, MCP, tracing, evals, memory
  and KG, with the other repos as libraries/formats, not as
  separate CLIs the user has to drive. No repo merges in this plan.

## Build order (each phase lands tested, like the v0.1.0 build)

1. Roles + shared plan + phase gates over the existing loop
   (planner/executor/verifier, build contract, checkpoint before
   compact). No new dependencies.
2. Token economics display + dollars-per-task gate + `--budget-usd`.
3. MCP client (stdio, one server), through the existing registry
   and human-only gate.
4. Memory + knowledge graph (JSONL, from the Agent Graph paper),
   wired into plan + compact.
5. Auto-evals (`oah run --eval`, revert test as an eval).
6. One-model out-of-the-box default + `oah init`.

Each phase: unit + integration tests vs mock servers (the v0.1.0
pattern), `cargo test` green, push, GAPS.md updated with the gap
each phase closes and the code that implements it.

## Decisions only the user can make

1. **The one out-of-the-box real model**: Muse model via Meta Model
   API key (pending his key), a local Ollama model, or another
   catalogue model? This decides Layer 1.
2. **First MCP server**: which server should the MCP client support
   first (e.g. filesystem, GitHub, browser, or one he already uses)?
3. **Single-model critic**: accept the advisory-only, flagged
   same-family critic in `--single-model` mode, or keep the
   cross-family critic mandatory and require a second model for any
   verified run?
4. **Graph storage**: JSONL first (no new dependency, matches
   sessions) or SQLite from the start?
5. **Build order**: phases in the order above, or MCP / memory first?

## What was deliberately NOT assumed

- No model was picked as the default — that is decision 1.
- No MCP server was picked — decision 2.
- No crate was assumed for the MCP client; the design says stdio +
  same registry, the crate choice is a build-time check.
- The orchestrator prompt's Neon/Hydrogen pairing was NOT copied:
  the Claude adaptation (Opus planner-reviewer + Sonnet executor,
  verifier different family) is the starting point, and the
  Antigravity 2.34.0 verifier downgrade caveat from that adaptation
  still applies — do not copy model names blindly.
