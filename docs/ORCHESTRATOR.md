# Orchestrator — Antigravity concept → harness implementation

Source: Varun Mohan's Antigravity orchestrator idea (Neon planner +
Hydrogen executor, `/swarm`, verifier agents), adapted for Claude
Code in `claude-agent-team/plans/orchestrator-prompt-claude-code.md`,
applied *inside* the harness in
`docs/plans/unified-loop-orchestrator.md`. This document maps each
concept to the code that implements it. All five build-order phases
landed Dec 1, 2026, and are wired into the loop and the CLI — this
is the completed map, not a plan. Three further systems landed
Dec 2, 2026 (general skills, model routing, lifecycle hooks); they
are mapped in their own rows below.

## The map

| Antigravity / orchestrator-prompt concept | Harness implementation |
|---|---|
| Planner / Executor / Verifier roles (Opus planner-reviewer + Sonnet executor + different-family verifier in the Claude adaptation) | `src/orchestrator.rs`: `Role` (Planner / Executor / Verifier), `RoleConfig { provider, model }`, `resolve_roles()` / `resolve_roles_pinned()` mapping each role to a provider/model. `oah orchestrate` runs three agents in sequence: planner → executor → verifier. **Per-role models are configurable** in `[orchestrator]` (`planner` / `executor` / `verifier` / `critic`, each `"<provider>:<model>"`): a pinned role runs on its own provider + model (recorded in the build trace's `meta.roles` and in each phase trace's model); unpinned roles use the run default, exactly as before. The critic pin attaches as a blocking critic to the build phase. Cross-family rules are checked against the *resolved* roles: verifier vs executor, critic vs executor **and** planner. A malformed pin is a hard config error; an unbuildable pin fails startup naming the role — never a silent fall back to the default. Precedence: explicit pin > router pick > primary/default (the router does not route orchestrate phase agents, so for orchestrate: pin > default). |
| Cross-family verifier (never the same model that wrote the code) | `resolve_roles()` reuses `crate::agent::validate_critic`: verifier family must differ from builder family. Same-family is rejected unless `--single-model` is passed, in which case the verifier is advisory-only, the run prints a visible warning, and `trace.meta.single_model` records it (wired in `Agent::run`). |
| Build contract (result, inputs, constraints, ownership, proof) | `src/orchestrator.rs`: `BuildContract` (serde). `parse()` reads JSON or short Markdown (`## Result` / `## Inputs` / `## Constraints` / `## Ownership` / `## Proof`); `validate()` fails naming every missing part; `to_markdown()` renders the shared plan file. `oah orchestrate --contract <file>` loads and validates it before any agent runs. |
| `/swarm` — parallel workers, one verifier per 2–4 workers | `src/orchestrator.rs`: `SwarmPlan { tracks: Vec<Track> }`, `Track { name, task, owned_files, done_criteria }`, `assign_verifiers()` (worker chunks per verifier), `extract_swarm_plan()` (a validated plan out of planner output). **Wired into `oah orchestrate`**: the plan comes from `--swarm <file>` or the planner's own output; the build phase fans out one delegated worker subagent per track (the same child-run machinery, caps, and depth rules as the `task` tool, via `Agent::run_delegated`), workers run **concurrently as tokio tasks**, then one fresh-context verifier agent per assignment reviews its workers' outputs and the verdicts feed the Ship gate like the critic's (any BLOCK blocks). A budget stop in any child — or the swarm's summed usage crossing the run budget — stops the swarm before verification and is recorded in the build trace (`swarm/build` span with per-worker/per-verifier child spans; `meta.swarm` carries stops, verdicts, `budget_stop`) and in the delegation log (reason `swarm fan-out`). A pinned critic, when set, adds one review pass over the combined swarm output. Stated limits: workers are scoped by prompt (owned files are declared, not enforced by the tool registry), and concurrency is cooperative async on one process — not OS threads or separate processes. |
| Phase gates — spec → plan → build → test → review → ship | `src/orchestrator.rs`: `Phase` + `PhaseEvidence { verify_passed, critic_passed }` + `can_advance(from, to, evidence)`. Phases advance one step at a time; Ship additionally requires `verify_passed` **and** `critic_passed == Some(true)`. `oah orchestrate` walks the gates and prints a phase report; a blocked gate means NOT SHIPPED (exit 2). Test evidence: with `[[checks]]` configured, `oah verify` runs and its result is the evidence; with no checks configured the gate blocks Ship — except in the scripted-demo mode, where there is nothing real to verify. |
| Phase-scoped tools (plan read-only, build adds write/edit/bash) | `src/orchestrator.rs`: `ToolPolicy::allowed_tools(phase)` + `check(phase, tool)`. Plan/Spec/Review: read, grep, glob, ls. Build: + write, edit, bash, task. Test: + bash. Ship: none — ship-shaped actions go through the human-only gate only. Enforced two ways: `AgentConfig.tool_allowlist` filters the tool *definitions* offered to the model (`Agent::tool_defs`), and the per-phase registry adds disallowed tools to the human-only list as a second layer. |
| Checkpoint before compaction (goal, owned paths, interfaces, test results, next action) | `src/orchestrator.rs`: `Checkpoint` (serde) + `to_json()` / `from_json()`. `Agent::run` writes a `SessionEvent::Checkpoint` to the session file before every compaction, built from the messages so far (goal = first user message, owned paths = files read/written/edited). `oah orchestrate` also builds one from the contract + run outcomes and prints it at the phase boundary. |
| One model out of the box (Layer 0: scripted fake as demo default) | `src/orchestrator.rs`: `DEMO_SCRIPT_JSON` — one read + one bash + finish. `src/main.rs` `setup()`: when no provider is given on the CLI or in config and no credential source exists for the default provider, the run falls back to the fake provider with this script and prints `no model configured — running the built-in demo (scripted fake provider, no model skill)`. Behaviour is unchanged when a real provider/key is configured. `oah run --provider fake` without `--script` now uses the same built-in demo instead of erroring. `oah init` writes a working `oah.toml` (demo default, budgets, full human-only list, one commented `[mcp]` server slot) and refuses to overwrite an existing file. |
| Token economics — per-step spend, dollars-per-task gate, delegation log | `src/economics.rs`: `SpendLedger` (one entry per LLM step; unknown cost stays unknown, never $0), `QueryBudget` + `check_before_step()` (the mechanical gate — refuses the next step before any tool runs when its projected cost would exceed the remaining budget; refuses outright in cost-capped mode when the model's price is unknown), `DelegationLog` (JSONL, delegated spend attributable per parent task), `SpendLimitEvent` (written to `trace.meta` when a run stops on a budget, so a cap is observable), `CacheReport` (cache-read accounting from `Usage`, priced from `pricing.rs`), `dollars_per_resolved()`. Wired in `Agent::run`: the ledger records every step (executor/critic/subagent), the gate runs before tool execution, delegated spend counts in the parent's totals, and `print_outcome` prints the spent-vs-budget line every run. |
| MCP system — stdio + HTTP clients, stdio server, same registry/gate/budgets | `src/tools/mcp.rs`: JSON-RPC 2.0 client (`McpClient::spawn` → `initialize` → `tools/list` → `tools/call` → `ping`), 30 s default timeout. Two transports behind one API: **stdio** (child process, newline-delimited, stderr passthrough, clean shutdown, kill-on-drop) and **streamable HTTP** (`url = "https://…"` in config instead of `command`: JSON-RPC over HTTP POST, single-JSON or SSE responses, `Mcp-Session-Id` captured at initialize and echoed after, static bearer token read from the env var named by `bearer_env` — never a token value in config or logs; no OAuth flow yet). Exactly one transport must be configured; both or neither is a hard error. `McpTool` implements the same `Tool` trait as the built-ins; its gate subject is `mcp:<server>:<tool>:<args-summary>`, so the human-only gate sees MCP calls. `src/tools/mcp_server.rs`: minimal stdio server exposing the 7 built-in tools (`oah mcp serve`), executing through `ToolRegistry` + `DenyGate`. Config: `[[mcp.servers]]` in `oah.toml`. `setup()` discovers each configured server at startup and registers its tools; a broken or unreachable server (either transport) warns and is skipped, never fails the run. Discovery fails closed: a server that cannot be described registers zero tools. Non-text content blocks are an honest error, never silently dropped. |
| Code mode — release-check as a built-in skill | `skills/release-check/SKILL.md`: the release-check skill (read task + acceptance cases + changed files → run the repo's real lint/type/build/test commands → exercise runtime behaviour → review diffs → return each failure with reproduction steps and an owner → report passed/failed/untested separately; never describe an unrun check as passed). `oah verify --release-check` prints the three-section report. "Untested" is precise: not executed (spawn failed, exit −1) or exited 0 having checked 0 items. A non-zero exit is failed even with 0 checked. Since Dec 2 the skill is also discovered and loadable through the general skills system (next row) — the hard-wired verify path is unchanged. |
| General skills system — SKILL.md discovery + on-demand loading | `src/skills.rs`: skills are directories containing `SKILL.md` (YAML frontmatter with at least `name` + `description`; the body is the instructions), discovered in precedence order from `./.oah/skills/`, `./skills/`, then `~/.config/oah/skills/`; the first definition of a name wins and shadowed copies warn. The built-in `release-check` is discovered by this same mechanism. The system prompt carries only the cheap listing (name + one-line description per skill); the `skill` registry tool loads a full body on demand, through the same human-only gate and result budget as every other tool, and each load is a tool span in the trace. `[skills] enabled` + `allowlist` in `oah.toml` gate the loadable set. A malformed `SKILL.md` warns and is skipped — it never fails a run. `oah skills list` shows discovered skills with their source paths. |
| Model adaptability — switching + failure-triggered routing | `src/config.rs` (`[models]` + `parse_model_spec`) + `src/agent.rs`: `primary = "<provider>:<model>"` feeds provider/model resolution below the CLI flags and the top-level fields; `fallback` + `escalate_after_failures = N` arm routing. While routing is active, provider errors are retried on the primary; after N *consecutive provider errors* (tool errors never count) the loop switches to the fallback for the rest of the run. A critic `VERDICT: BLOCK` also records a switch, which `oah chat` applies from the next turn (sticky for the session). Every switch is recorded four ways: a `ModelSwitched` session event, `trace.meta.model_switches` (+ `final_model`), a user notice, and a run warning — never silent. Spend stays attributed per step, and `SpendLedger::spend_by_model()` groups it per (provider, model): the run summary prints a spend-by-model line when two models served a run, with unknown prices staying unknown per group. In `oah chat`, `/model <provider>:<model>` switches mid-session (bare `/model` shows the current model). No `[models]` section = behaviour exactly as before. That switching is failure-triggered only; picking a model up front is the router's job (next row). |
| Auto-decision — the model router picks the model | `src/router.rs` + `src/spec.rs::model_caps` + wiring in `src/agent.rs` / `src/main.rs`: with `[models] mode = "router"`, the harness classifies each task deterministically (keyword/signal table, zero model calls — see the router section below) and picks from the candidate pool by class fit (curated capability tier), then known catalogue price, then context window — with recorded run outcomes reordering candidates within a fit group once a model has a proven track record (see "Outcome-fed routing" below). Every pick is recorded as a `ModelSelected` session event + `trace.meta.model_decisions` and announced in one line. `oah route "<task>"` is the dry run. Subagent delegations are classified and routed per subtask. `mode = "manual"` (the default, and no `[models]` section at all) is exactly the pre-router behaviour. |
| Auto events — lifecycle hooks | `src/hooks.rs` + loop wiring in `src/agent.rs`: the loop emits ten events — `run_started`, `run_finished`, `pre_tool`, `post_tool`, `pre_compaction`, `budget_warning` (once, at ≥80% of a known cost budget), `budget_stopped`, `eval_finished`, `model_switched`, `skill_loaded`. Every event lands in the trace as a span (kind `"other"`, name = the event, payload in `inputs`) so evals can grade them, whether or not hooks are configured. `[[hooks]]` entries in `oah.toml` (`event`, `command`, `timeout_secs` default 10) run via `bash -c` with the event JSON on stdin; stdout is captured into the span, truncated at 4,000 chars. A failing, unspawnable, or timed-out hook warns and never crashes the run — except a `pre_tool` hook exiting with code 2, which denies that tool call with the human-only gate's semantics (the model sees the denial; the run continues). Unknown event names are dropped with a startup warning. `eval_finished` fires from the CLI beside the eval span (appended after grading, like the eval span). |
| Tracing — every run emits a trace; the whole loop is visible in it | `src/trace.rs` (unchanged format) + wiring: every `oah run` and `oah chat` (last turn) writes its trace; spans now cover plan/tool-selection (via the ledger), compaction checkpoints, MCP calls (through the shared registry), eval results (`eval` span), lifecycle events (kind `"other"` spans — see the hooks row), and memory ids (`trace.meta.memory_ids`) plus `single_model`, `spend_limit`, and `model_switches`/`final_model` when routing switched models. |
| Auto evals — `oae replay` as the verifier gate | `src/eval.rs`: `EvalRunner` locates `oae` (PATH → `OAH_OAE_PATH` / `[eval] oae_path` → `python3 -m openagenteval` from the repo checkout) and grades the run's own trace with `oae replay` against a synthesised one-case dataset with trajectory-only evaluators (no expected answer is invented). `oah run --eval` (or `[eval] auto_eval`) appends the eval span and exits 2 when the eval fails. When no evaluator is found the verdict is an honest skip, never a fake grade. Honest-cost rule at the verdict layer: when the trace says its cost is unknown, `dollars_per_resolved` is forced to `None` even if `oae` printed a figure — `oae` prices unknown models at $0. |
| Memory — session memory + recall before planning | `src/memory.rs`: `MemoryStore` (JSONL, same layout as sessions), token-overlap retrieval (shared-token score, ×1.5 for failure verdicts/signatures, recency bonus; zero-overlap is never a hit). `Agent::run` recalls before planning and inserts the brief as a user message after the task; the injected memory ids go in `trace.meta.memory_ids`. `oah memory search <query>` lists hits. No embeddings, no SQLite, no new dependencies. |
| Knowledge graph — agent-graph state | `src/graph.rs`: the Agent Graph paper's node types (Agent, Run, Task, Span, Artifact, Check, Verdict, Failure, Memory, EvalCase) and edge families (causal, dependency, provenance, similarity + Used, ProducedBy, Verifies, DerivedFrom, DependsOn, FailedWith), stored as two JSONL files. `extract_from_trace` is deterministic extraction from recorded facts only (files touched, commands run, failure signatures, check outcomes). `verify_invariants` checks the paper's three invariants (every Verdict justified by a Check; every Memory derived from a Run; spans form a causal chain). Every run records its trace in the graph and appends a memory (with the `DerivedFrom` edge); verify runs record their checks. `oah graph file|failures|memories|check`. |
| Agent teams — named agents, mailboxes, shared context, task board | `src/team.rs` + `src/worktree.rs` + the `team`/`context` tools and chat commands: a persistent team per session with named agents (own model via pin > router > session, own budgets, own child session), a persisted mailbox per agent (note / ask / follow-up / stop, delivered at step boundaries), a blackboard (shared key→text store, mirrored to the graph), a task board (claim/complete/block), three-pillars provisioning at spawn (access / knowledge / tools, stored on the roster entry and injected compactly into the agent's prompt), and per-agent git worktrees (`oah-team/<name>` branches) when the run is inside a repository. Off by default (`[team] enabled = true`). See the Agent Teams section below. |
| Loop — run-check-act cycles | `src/looping.rs` + `cmd_loop` in `src/main.rs`: `oah loop "<task>" --check "<command>"` repeats one agent run per cycle, runs the check after each, and feeds the check's failing output into the next cycle's prompt until it passes; stops honestly on max cycles, the loop's total budget, a check that cannot run, a cycle error, or the human-only block. `--watch-pr [<n>]` is the PR/CI recipe (check = `gh pr checks <n>`; the loop never pushes). See the Loop section below. |

## The model router (auto-decision)

The router answers the question users should not have to answer
blindly: *which model should run this task?* It is opt-in
(`[models] mode = "router"` in `oah.toml`); manual mode is the
default and is unchanged. It makes **zero model calls** — the
decision is deterministic and fully recorded.

**Classification** (`router::classify`, table-driven, no ML, no
embeddings). Signals, in precedence order:

1. `long_context` — the estimated prompt is ≥ 32,000 tokens, or
   the task names ≥ 6 file references. Input size dominates
   wording: a window that cannot hold the input fails however the
   task is phrased.
2. The class with the most keyword hits among `code` (fix, bug,
   debug, implement, refactor, compile, build, test, code,
   function, patch, failing, crash, lint, edit, repo — plus file
   references when a code keyword is present or ≥ 3 files are
   named), `reasoning` (plan, design, analyze, compare, prove,
   explain, why, trade-off, evaluate, architecture, strategy,
   decide, review, research), and `quick` (summarize, extract,
   format, translate, list, rename, convert, shorten, sort, count).
   Ties break code → reasoning → quick.
3. `general` — nothing scored.

**Scoring** (`router::decide`), per candidate, from the harness's
own catalogue only:

- **Fit**: the model's curated tier (`spec::model_caps`:
  frontier / strong / standard / fast) mapped to the class. For
  most classes stronger is a better fit; `quick` inverts the scale
  (adequacy — the smallest tier that does the job ranks first).
  Code-specialized names (codex / codestral / coder) get a +1 bump
  for code, reasoning-specialized names for reasoning. A model
  with **no tier data is "unknown fit" and never outranks a
  known-fit model on fit**.
- **Cost**: the estimated task cost from `pricing.rs` (the run's
  prompt tokens, or a documented 4,000-token assumption, plus
  1,000 output tokens). Within the same fit, a known price beats
  an unknown one and the cheaper known price wins. **An unknown
  price is unknown — neutral, never $0, never "free".**
- **Context window**: for `long_context`, a candidate whose
  verified window cannot hold the input is ineligible — but only
  when at least one candidate's window is verified sufficient;
  otherwise nobody is filtered and the reason says so.

**Budget**: `router_budget_per_task = <dollars>` — when set, only
known-price candidates within the budget are considered. If none
fits, the cheapest known-price candidate runs anyway and the
decision records `over_budget` with the reason in words. If no
candidate has a known price, the budget cannot be applied and the
decision says that too.

**Config**:

```toml
[models]
mode = "router"                 # default "manual"
candidates = ["anthropic:claude-sonnet-4-5", "anthropic:claude-haiku-4-5", "openai:gpt-5-mini"]
router_budget_per_task = 0.05   # optional
```

Without `candidates`, the pool is primary + fallback. A CLI
`--provider/--model` pair joins the pool. A candidate that cannot
be built at startup warns and drops out; an empty pool is a hard
error. The cross-family critic invariant is validated against
every candidate. The configured primary is still built at startup
(it is the session default and the `oah orchestrate` model), so it
must be buildable even in router mode.

**Behaviour**: `oah run` classifies once at start and runs on the
pick; the failure-triggered fallback still applies on top. `task`
subagent delegations are classified and routed per subtask, and
the child's spend is attributed to the model that actually ran it.
`oah chat` re-classifies every turn; `/model` pins a model, and
pinned turns are recorded as manual decisions; a fallback switch
in router-mode chat lasts only for its turn (the router re-decides
the next one). Every decision lands in the session
(`model_selected` event), in `trace.meta.model_decisions` (so
`oah run --eval` and reports see it), and in a one-line notice.
`oah route "<task>"` prints the classification, the ranked
candidates with fit/cost (or "unknown"), and the pick + reason —
it builds no providers and calls no model.

**Outcome-fed routing** (`src/outcomes.rs` +
`router::decide_with_outcomes`): the catalogue above is the prior;
recorded run outcomes are the feedback. Every finished run that
used a model appends one record to `outcomes.jsonl` in the oah
data dir (next to `lessons.jsonl`), extracted deterministically
from trace facts at the same capture points the lessons loop
uses — run/chat end, loop cycles, subtask completions, verify —
with the lessons loop's own signal definitions, so "a check"
means the same thing in both loops. A record names the provider
and the model the run *started* on, the router decision's task
class (or `unrouted` when the model was manually chosen or
pinned — manual runs are evidence too), whether the run
completed, check pass/fail counts when checks ran, the critic
verdict when present, the eval verdict when graded, whether the
run had to switch away from the model over provider errors, and
the stop reason.

The evidence model, per (provider, model, task class):

- **Strong success**: the run completed AND carried at least one
  positive evaluative signal (checks ran and all passed, an eval
  pass, a critic pass) AND no negative one.
- **Strong failure**: any negative signal (a failed check, an
  eval failure, a critic BLOCK), whatever else happened.
- **Weak evidence**: no evaluative signal at all. The run still
  records its completion and provider-error facts, and counts in
  run totals — but never in a success rate.

What a track record may do, applied after catalogue scoring and
the window/budget filters, in `decide_with_outcomes`:

- **Threshold first**: a (model, class) record speaks only with
  ≥ 3 strong outcomes behind it. Below that, the candidate's
  evidence says "insufficient history (n strong outcomes)" and
  the catalogue ranking stands, untouched.
- **Within a fit group only**: proven candidates are ordered by
  strong success rate (successes / strong outcomes). Unproven
  candidates stand at a neutral 0.5 — a proven record must beat
  a coin flip to outrank an unproven one, and falls below it
  when worse. Ordering never crosses fit groups: history cannot
  lift an unknown-fit model above a known-fit one, or a weaker
  tier above a stronger one.
- **Reliability demotion**: reliability is per-model, not
  per-class — a model with ≥ 2 provider-error switches in its
  last 10 runs (any class) is demoted below equally-fitting
  reliable candidates.
- **Never**: outcomes do not change eligibility (the budget and
  window filters are untouched, and an over-budget candidate is
  not rescued), do not override a pin or a `/model` choice (the
  router is not consulted there), and cannot demote the only
  eligible candidate away — demotion is relative order within a
  group, nothing more.

Every decision made with a non-empty ledger attaches each
candidate's evidence (runs, strong successes/failures, the rate
when proven, the reliability flag, and a note in words) to the
decision record, and the reason says what the history did —
moved the pick (and from whom, and why), confirmed it, or stood
aside for insufficient history. `oah route` shows the same
evidence per candidate; `oah models` prints the track-record
table (per model + class: runs, strong pass/fail, switches,
rate); `oah doctor` reports how many models have track records.
With no ledger — or an empty one — decisions are byte-identical
to the catalogue alone.

**Honest limits**: the classifier is a heuristic over the task
text — it will sometimes misclassify, and the recorded signals let
you see why. Tiers are curated only for models already in the
catalogue, and only as coarse tiers; anything else is unknown fit.
There is no live-cost learning: prices come from the static
catalogue table and estimates use fixed output-token assumptions.
Outcome history has its own limits: samples are small (the
threshold is 3 strong outcomes, not 300 — treat rates as
evidence, not truth), class labels come from the keyword
classifier, so a misclassified task teaches the wrong class row;
a run that switched models mid-run credits its completion to the
model it started on, with the switch flagged rather than hidden;
and a model's record says nothing about *why* it failed — that
is the lessons loop's job, not the router's. `oah orchestrate`
phase agents are not routed (they run on the configured primary).

## Agent Teams

The Claude-style team layer: instead of one-shot subagents that
return a single result, a session can hold a **persistent team**
of named agents that run concurrently, exchange messages, share
context, divide up a task board, and be observed, steered, and
questioned while they work. It is off by default:

```toml
[team]
enabled = true
max_agents = 8                        # default 8; a spawn past the cap is refused
default_agent_budget_tokens = 50000   # optional per-agent cumulative cap
worktrees = true                      # default: on when the run is in a git repo
```

Bad values fail closed at startup (a zero cap or budget is a
config error, never a silent default). With teams off, the `team`
and `context` tools are absent and chat team commands report
that teams are off; behaviour is otherwise unchanged.

### The model

A `Team` belongs to one session (`src/team.rs`). Its state lives
beside the session file in a `<session>.team/` directory:
`team.json` (roster), `blackboard.json`, `board.json`, one
`mailbox-<name>.jsonl` per agent, and one `<name>.session.jsonl`
transcript per agent. Everything is inspectable after the fact —
`oah agents --session <file>` renders roster + board +
blackboard from those files with no model calls.

An agent has a name (given or auto `agent-1`, `agent-2`, …), a
role string, its own provider/model (resolved by the usual
precedence: explicit pin > router pick > session model — a pin
the session cannot build is refused honestly), its own budgets
(the subagent caps, plus the optional cumulative
`default_agent_budget_tokens`), and a lifecycle state:
`starting / running / waiting_input / done / failed / stopped`.
Agents run as **concurrent tokio tasks in the one harness
process** — cooperative async, the same honest concurrency model
as the swarm, not OS threads or separate processes. Team agents
are depth-1: a member may use the one-shot `task` tool under the
existing depth rules, but it cannot spawn a team of its own.

### Mailbox and steering

Every agent has an inbox (a tokio channel for live delivery plus
the persisted JSONL mailbox). Message kinds:

- `note` — fire-and-forget information.
- `ask` — expects a reply; carries a correlation id. The reply
  completes the waiting caller and is also persisted to the
  asker's mailbox.
- `follow_up` — a new instruction appended to the agent's work;
  to an idle agent it resumes the agent.
- `stop` — ends the agent's run at its next step boundary.

Delivery to a running agent happens **at its next step
boundary** (the loop drains its inbox between model calls).
Senders are the user (chat/CLI), the lead (the `team` tool), and
other agents (agent-to-agent asks and notes are allowed). Every
message is written to the trace (a `team_message` span) and to
the delegation log with sender/recipient/kind, so the whole
conversation is auditable.

Two boundary rules keep asks from ever being lost silently. An
ask that arrives after a run's last step boundary is *absorbed*:
it is answered from that run's final text (the agent never saw
the question as a separate turn — that is the honest semantics
of the answer). An `ask` to a finished agent resumes it for one
run to answer, within its remaining budget; if the budget is
exhausted, the ask fails immediately saying so, and is not
delivered. Asks addressed to `lead` or `user` are refused with
the reason (they have no answering run) — send a note instead.

### Shared context (blackboard)

The blackboard is a team-scoped key→text store any member can
read/write through the `context` tool (or the `team` tool's
context verb). Rules: last-writer-wins per key, with the writer
and timestamp recorded; the store is persisted as JSON and
mirrored to the Agent Graph as nodes. When an agent finishes a
run, its final text is posted automatically as
`result:<agent-name>`. The lead sees a compact digest (keys +
first lines, bounded) in a member's spawn context and on demand
— the whole store is never dumped unbounded.

### Task board

A deliberately small shared task list: title, owner (agent name
or unclaimed), status (`open / claimed / done / blocked`), an
optional `blocked_by` name string, and a short result note on
completion. A claim on an already-claimed task is refused and
the refusal is recorded; board events land in the trace. This is
the progress-tracking surface — no dependency graphs beyond the
`blocked_by` string.

### The lead's `team` tool

Verbs: `spawn(name, task, role?, model?)`, `message(to, kind,
text)`, `ask(to, text)` (blocks for the reply with a bounded
wait; a timeout is an honest error, and a late reply still lands
in the asker's inbox), `board` (list/add/claim/complete/block),
`context` (read/write/list), `status` (every agent: state,
current step, spend so far, last activity), `stop(name)`. All
verbs pass the human-only gate and budgets like any tool. A
spawn past `[team] max_agents` is refused, and a spawn that
would exceed the run's remaining token budget is refused
honestly.

### User surfaces

In `oah chat`:

- `/agents` — the roster: name, state, model, spend, current
  activity, result preview, branch.
- `/focus <name>` — subsequent plain lines go to that agent as
  follow-ups (its reply prints when it is idle or finishes);
  the prompt shows `[<name>]> ` while focused. `/focus lead` (or
  `main`) returns. Focus is a chat-UI concept only — it never
  changes permissions.
- `/ask <name> <question>` — one-shot ask; the reply prints.
- `/board` — the task board.
- `/teamstop <name>` — request an agent's stop.

Leaving chat stops the team (bounded wait) and folds the
remaining team spans into the session trace. In `oah run`, the
run is not over until the team is idle: member traces and spend
roll up into the lead's trace and ledger before either is
written or graded, so `oah run --eval` grades the whole team's
work. The run summary gains a spend-by-agent line (the by-model
view is unchanged).

### Provisioning (three pillars)

The Anthropic talk's rule — an agent needs *access*, *knowledge*,
and *tools* — is made explicit at spawn. When a team agent is
spawned, the harness assembles a **provisioning record** with three
sections and stores it in three places: the agent's persisted
roster entry (`team.json`), a `team_provision` span in the team
trace, and — rendered compactly, bounded at 1,500 characters with
truncation marked — the member's own system prompt, so the agent
itself can see its scope, its branch, and what knowledge it was
handed. Resumed runs reuse the spawn-time record; it is assembled
once, at spawn.

- **ACCESS** — the agent's effective tool allowlist (its real
  offered tool names, after role/config/team rules), the
  human-only subjects in force for it, its workspace (its own
  worktree path + branch, or the shared directory when not
  isolated — never faked), and its token/step budgets.
- **KNOWLEDGE** — the memory recall results for its task (the
  recalled memory ids + one-line titles, from the same
  `recall_for_task` the run itself uses; when recall returns
  nothing the section records an explicit empty list — the
  section is never omitted), the blackboard keys visible at
  spawn, and the names of the skills available to it.
- **TOOLS** — its final tool list by name, split by origin:
  built-ins, MCP tools, harness loop tools (`task`/`team`/
  `context`/`skill`), with counts and a flag for the `skill` tool
  when skills are enabled.

Surfaces: `oah agents --provision <name>` renders one agent's
full record after a session; in chat, `/agents <name>` does the
same. A bare `oah agents` / `/agents` still lists the roster.
Scope note: provisioning is a **team-agents** feature — swarm
workers and orchestrate phase agents do not get provisioning
records (their scope is the phase tool policy and the build
contract).

### Git worktree isolation

When the run's working directory is inside a git repository and
`[team] worktrees` is not disabled, each spawned agent gets its
**own git worktree on its own branch** (`oah-team/<agent-name>`,
created from the current HEAD, under the team dir's
`worktrees/` folder). Its file tools and bash are rooted in that
worktree (its own `task` delegations inherit the root), and its
system prompt names the branch. Two agents can edit the same
path without colliding; the main tree is never touched.

Outside a git repository — or if worktree creation fails — the
agent falls back to the shared directory, and that is recorded
visibly: a `team_worktree` trace event and a note on the agent's
status. Isolation is never pretended.

On completion, the agent's status and its blackboard result
record the branch, the commits it made (subjects), and a diff
stat against the base it started from, plus an uncommitted-
changes count when it left any. **The harness never merges and
never pushes.** Merging a branch is a normal git action for the
user or lead (and `git push` / `git merge` are already on the
default human-only gate list).

Worktrees are kept after the run for inspection. `oah agents
--clean [--session <file>]` removes finished agents' worktrees:
a worktree with uncommitted changes is refused and its changes
are listed; a removed worktree's branch is deleted only when it
carries no commits beyond its base — a branch with commits is
kept, and the report says so.

Swarm workers do **not** get worktrees: `oah orchestrate` phases
share one workspace by design (the tester must see the files the
executor wrote), so isolation would break the phase chain.
Worktree isolation is a team-agents feature.

### Honest limits

- Concurrency is async tasks in one process. A stop lands at
  the agent's next step boundary — a long provider call or tool
  call is not interrupted mid-flight.
- Ask-resume is one run per ask, within the agent's remaining
  budget; there is no background "always listening" agent.
- Two agents asking each other simultaneously deadlock until
  one side's ask times out (the timeout error is honest, and
  the late reply still lands in the asker's inbox).
- Teams are per-session. There are no cross-session teams, no
  team persistence across processes beyond the inspectable
  files, and no live-monitoring dashboard — `/agents` and
  `oah agents` are the status surfaces.
- Worktree cleanup is manual (`oah agents --clean`); kept
  branches accumulate until the user merges or deletes them,
  like any other git branches.

## The loop (`oah loop`)

The "/loop" idea from the same Anthropic talk: an agent that keeps
working a problem in cycles until a check passes — the shape of
"watch this PR and fix its CI overnight".

```bash
oah loop "make the test suite green" --check "cargo test" [--max-cycles N] [--interval-secs S]
oah loop --watch-pr [<number>]        # the PR/CI recipe
```

### The cycle model

One cycle is **one ordinary agent run** of the task — same
providers, gates, budgets machinery, hooks, skills, and (when
`[team]` is enabled) the same team behaviour as `oah run`; a
cycle is not special-cased. After each cycle the harness runs the
check command itself (`bash -c`, in the loop's working directory —
the same shell path the agent's `bash` tool uses). Exit 0 means
the goal is met and the loop stops with success. On failure, the
next cycle's prompt is the task plus the check's failing output
(stdout+stderr, tail-capped at 4,000 characters, truncation
marked) as a follow-up instruction: *"the check failed with: …
fix it"*. The first cycle uses the plain task. Between cycles the
loop waits `--interval-secs` (default 0) with a plain sleep — no
busy spin.

Everything is linked under one **loop id**: cycles append to one
session file (one segment per cycle, task ids
`<loop-id>/cycle-<n>`, so the whole loop replays as one
conversation), and each cycle writes its own trace carrying
`loop_id`, `loop_cycle`, `loop_check`, and `loop_check_passed` in
its meta. At the end a summary prints the cycles run, each cycle's
outcome + spend, the total spend, and the final state. Exit code:
0 only when the check passed; 2 for every other stop.

### Stop conditions (each recorded with its reason)

- **Check passed** — success.
- **Max cycles** — flag `--max-cycles` wins, then `[loop]
  max_cycles` in `oah.toml`, then the default 10. A configured or
  passed 0 is a hard error (fail-closed), never an infinite loop.
- **Total budget exhausted** — one budget across *all* cycles
  (`--budget-tokens` / `--budget-cost`, or the run defaults). Each
  cycle's agent is built with only the remaining budget, so the
  existing per-run gate enforces the total; per-cycle spend is
  ledgered separately and in total. As elsewhere, when a model's
  price is unknown the cost budget cannot be enforced — the loop
  says so in the summary rather than pretending.
- **The check cannot run** — a spawn failure (e.g. the working
  directory is gone) stops the loop honestly: the check is
  reported as *not run*, never as a pass or a fail.
- **A cycle errored** — the run itself failed to execute; the
  loop stops with the error rather than cycling on a broken setup.
- **The human-only block** — if a cycle's work was denied a
  human-only action (the run records those subjects structurally,
  from both gate paths) *and* the check still fails, the loop
  stops and reports exactly that: `fix prepared, blocked on a
  human-only action: <subject>`. It never retries around the gate
  and never asks the model to evade it. A cycle that merely
  *mentions* needing a human but was denied nothing does not stop
  the loop — only a real gate denial counts.

### The PR/CI recipe and the push rule

`oah loop --watch-pr [<number>]` wires the check to a pull
request: without a number it resolves the current branch's PR via
`gh pr view`; the check is `gh pr checks <number>` (harness-run,
read-only). The task defaults to: *"The PR's CI is failing. Read
the failing checks, fix the code locally, and re-run the relevant
tests."* Pre-flight is honest: if `gh` is not on PATH, or no PR
can be resolved, the loop stops **before cycle 1** saying so —
it never fabricates a check result.

**The loop never pushes.** `git push` is on the human-only list,
and that is by design: the agent fixes the code locally, and when
the fix is ready but CI can only go green once the fix is pushed,
that is exactly the human-only block stop above — the summary
tells the user the fix is ready and needs *their* push. This is
the designed behaviour, not a bug.

`oah run --eval` interplay is intentionally **not** wired for
loops in this version: a cycle is a normal run and its trace can
be graded with `oae replay` directly, but `oah loop` takes no
`--eval` flag and a failing eval does not stop a loop.

## Browser access via Playwright MCP

The harness has no built-in browser; browsing is an MCP server
like any other tool provider. To give the agent a real browser,
wire Microsoft's Playwright MCP server into `oah.toml` over the
stdio transport:

```toml
[[mcp.servers]]
name = "playwright"
command = "npx"
args = ["-y", "@playwright/mcp@latest", "--headless"]
timeout_secs = 120
```

Its tools (`browser_navigate`, `browser_snapshot`,
`browser_click`, …) register through the same tool registry as
every other MCP server, so the human-only gate, result budgets,
and trace spans apply unchanged. Any other browser MCP server
wires in the same way — only `command`/`args` change. The server
needs Node.js (for `npx`) and a browser binary Playwright can
launch (its default Chrome channel, or `--executable-path` /
`--browser` pointing at one you have).

**Verification (Dec 2026, this dev environment).** The wiring
above was run for real against `@playwright/mcp` 0.0.86: the
server connected over stdio and **25 tools registered** into the
registry, and a scripted `oah run` issued real `browser_navigate`
and `browser_snapshot` calls through the registry to the server.
The calls reached the server and returned its error, because no
launchable browser binary exists in this environment: the default
Chrome channel is not installed (`/opt/google/chrome/chrome`
absent), and the one Chromium present is a managed internal build
that exits at startup on a policy check. So: transport, tool
discovery, and tool calls are proven end to end; an actual page
load is **not** proven here — it needs `npx playwright install
chrome` (a browser download) or any standard Chrome/Chromium on
the machine. On a normal user machine with Chrome installed, no
extra step is expected.

## What was deliberately NOT copied, and why

- **Neon / Hydrogen model names.** The Antigravity pairing does not
  transfer: in Antigravity 2.34.0 the Neon-verifier part silently
  downgrades to Hydrogen, and Neon is excluded from the Executor
  dropdown (verified Nov 21, 2026, Google AI Developers Forum). The
  harness copies the *discipline* (strong planner, cheap executor,
  different-family verifier) and resolves models from its own
  catalogue (`src/spec.rs`), never from Antigravity's names.
- **`/swarm` as a standalone command.** Antigravity's `/swarm` has
  no harness command of its own; the fan-out lives inside
  `oah orchestrate` (see the map row above), driven by `--swarm`
  or the planner's plan.
- **A picked default real model.** No Layer-1 model is chosen —
  that is a user decision (design doc, decision 1). The
  out-of-the-box default is the scripted demo only, clearly labelled
  as having no model skill.
- **A picked MCP server.** No server is chosen; `oah.toml` carries
  one commented slot and the user picks which server to connect.
- **Blind trust in the verifier.** A same-family verifier is not
  silently accepted: it is rejected by default and, under
  `--single-model`, downgraded to advisory-only with a printed
  warning and a trace record.
- **`oae` as a hard dependency.** Auto-eval degrades to an honest
  skip when OpenAgentEval is not installed; nothing is graded by a
  grader that is not there.
- **Embeddings / vector search / SQLite for memory.** Retrieval is
  token-overlap over JSONL; learned similarity edges are future
  work, not implemented. The graph is two JSONL files, same format
  as sessions.
- **Cost-based switching.** The failure-triggered routing above
  switches on failure (provider errors, critic rejection) only —
  it never moves a run mid-flight because another model is
  cheaper. Up-front model *selection* is a different, separate
  system: the opt-in router (see "The model router" above) picks
  once per task by fit first and cost second, from the static
  catalogue. Do not describe either as live cost optimization:
  neither learns prices or outcomes at runtime.
- **A hook sandbox.** Hooks are the user's own shell commands,
  run with the user's permissions. The harness bounds them
  (timeout, output cap, deny only via `pre_tool` exit 2) but does
  not sandbox them — the same trust model as a shell profile.

## Still open (not hidden)

- **Track file-scoping enforcement.** Swarm workers are scoped by
  prompt: each track's `owned_files` are declared in its task text,
  not enforced by the tool registry. Enforcing them needs a
  per-child `ToolRegistry` change.
- **Keep-warm enforcement / cache-safe compaction.** `keep_warm` is
  a policy flag plus accounting (`CacheReport`); compaction still
  drops the middle of the message list, which can include cached
  prefix content. Do not claim keep-warm is enforced.
- **Subagent traces as separate run subgraphs.** `extract_from_trace`
  flattens nested spans depth-first; a subagent's spans appear in
  the parent's chain, not as their own Run node.
- **Agent-team growth edges.** Teams are per-session (no
  cross-session teams, no team handoff between processes),
  asks to the lead/user are notes-only (they have no answering
  run), and swarm workers do not get worktree isolation (the
  orchestrate phases share one workspace by design). See the
  Agent Teams section's honest-limits list.
- **Provisioning scope.** Three-pillars provisioning records are
  assembled for team agents at spawn; swarm workers and
  orchestrate phase agents do not get them (their scope is the
  phase tool policy + the build contract). Extending the record
  to the swarm is open.
- **Loop limits.** `oah loop` has no `--eval` interplay (a
  cycle's trace can be graded with `oae replay` directly, but an
  eval verdict does not stop a loop), and a loop is a foreground
  process — there is no daemon mode or scheduler; run it under
  your own supervisor for overnight work.
- **MCP non-text content blocks** (images, resources) are an honest
  error today, not rendered. Multi-server tool-name collisions are
  not namespaced (one server at a time is the supported shape).
- **Live-model runs.** No real model calls were made while building
  this — no API keys exist in the development environment. The
  first live run needs the user's API key via the secure flow, never
  in chat.
- **Limits of the Dec 2 systems.** Skills: a skill body is prompt
  content, not code — loading one spends the LLM steps that follow
  it (the load itself is a trace tool span; the ledger records LLM
  steps, so there is no separate per-skill dollar figure). Routing:
  subagents do not inherit a mid-run switch (they run on the
  configured models; routing applies per run), and `oah orchestrate`
  phase agents carry hooks but no fallback — routing is wired for
  `oah run` / `oah chat`. Hooks: `budget_warning` only fires when
  the model's price is known (an unknown price cannot be compared
  to a budget honestly).
- **Router limits.** The classifier is a keyword heuristic over
  the task text (signals are recorded with every decision, so a
  wrong class is at least explainable). Capability tiers are
  curated only for catalogue models — a model outside the table
  is unknown fit forever until someone curates it. Estimates use
  the catalogue's static prices and a fixed 1,000-output-token
  assumption; there is no live-cost learning. Run outcomes DO
  feed back into picks (see "Outcome-fed routing" above), but
  only within a fit group, only past a 3-strong-outcome
  threshold, and only as recorded evidence — small samples and
  keyword-derived class labels bound how much that evidence can
  mean. `oah orchestrate` is not routed. In router mode the configured primary must still be
  buildable at startup (it backs orchestrate and the session
  default), even though routed runs start on the pool's pick.
