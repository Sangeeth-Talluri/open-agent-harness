# Orchestrator — Antigravity concept → harness implementation

Source: Varun Mohan's Antigravity orchestrator idea (Neon planner +
Hydrogen executor, `/swarm`, verifier agents), adapted for Claude
Code in `claude-agent-team/plans/orchestrator-prompt-claude-code.md`,
applied *inside* the harness in
`docs/plans/unified-loop-orchestrator.md`. This document maps each
concept to the code that implements it. It grows one slice at a time;
sections for later slices are stubs at the bottom.

## This slice (build-order phases 1 + 6)

| Antigravity / orchestrator-prompt concept | Harness implementation |
|---|---|
| Planner / Executor / Verifier roles (Opus planner-reviewer + Sonnet executor + different-family verifier in the Claude adaptation) | `src/orchestrator.rs`: `Role` (Planner / Executor / Verifier), `RoleConfig { provider, model }`, `resolve_roles()` mapping each role to a provider/model. `oah orchestrate` runs three agents in sequence: planner → executor → verifier. |
| Cross-family verifier (never the same model that wrote the code) | `resolve_roles()` reuses `crate::agent::validate_critic`: verifier family must differ from builder family. Same-family is rejected unless `--single-model` is passed, in which case the verifier is advisory-only and the run prints a visible warning. `AgentConfig.single_model: bool` (default `false`) records the opt-in. |
| Build contract (result, inputs, constraints, ownership, proof) | `src/orchestrator.rs`: `BuildContract` (serde). `parse()` reads JSON or short Markdown (`## Result` / `## Inputs` / `## Constraints` / `## Ownership` / `## Proof`); `validate()` fails naming every missing part; `to_markdown()` renders the shared plan file. `oah orchestrate --contract <file>` loads and validates it before any agent runs. |
| `/swarm` — parallel workers, one verifier per 2–4 workers | `src/orchestrator.rs`: `SwarmPlan { tracks: Vec<Track> }`, `Track { name, task, owned_files, done_criteria }`. `verifier_count()` + `validate()` (error on 0 verifiers) + `ratio_warning()` (warn when workers-per-verifier is outside 2–4). Note: this slice defines the plan shape and the ratio rule; actually spawning one subagent per track rides the existing `task` subagent mechanism and is wired by a later slice (see INTEGRATION.md). |
| Phase gates — spec → plan → build → test → review → ship | `src/orchestrator.rs`: `Phase` + `PhaseEvidence { verify_passed, critic_passed }` + `can_advance(from, to, evidence)`. Phases advance one step at a time; Ship additionally requires `verify_passed` **and** `critic_passed == Some(true)`. `oah orchestrate` walks the gates and prints a phase report; a blocked gate means NOT SHIPPED (exit 2). |
| Phase-scoped tools (plan read-only, build adds write/edit/bash) | `src/orchestrator.rs`: `ToolPolicy::allowed_tools(phase)` + `check(phase, tool)`. Plan/Spec/Review: read, grep, glob, ls. Build: + write, edit, bash, task. Test: + bash. Ship: none — ship-shaped actions go through the human-only gate only. `oah orchestrate` enforces this at execution time via per-phase registries (see "Known limits" below). |
| Checkpoint before compaction (goal, owned paths, interfaces, test results, next action) | `src/orchestrator.rs`: `Checkpoint` (serde) + `to_json()` / `from_json()`. `oah orchestrate` builds one from the contract + run outcomes and prints it at the phase boundary. Persisting it into the session file before compaction needs a `SessionEvent` change — see INTEGRATION.md. |
| One model out of the box (Layer 0: scripted fake as demo default) | `src/orchestrator.rs`: `DEMO_SCRIPT_JSON` — one read + one bash + finish. `src/main.rs` `setup()`: when no provider is given on the CLI or in config and no credential source exists for the default provider, the run falls back to the fake provider with this script and prints `no model configured — running the built-in demo (scripted fake provider, no model skill)`. Behaviour is unchanged when a real provider/key is configured. `oah run --provider fake` without `--script` now uses the same built-in demo instead of erroring. |
| `oah init` | `src/main.rs` `cmd_init()`: writes a working `oah.toml` (demo default `provider = "fake"`, `model = "fake-1"`, budgets, the full human-only list, one commented `[mcp]` server slot) in the current directory; refuses to overwrite an existing file. |
| `--single-model` | Flag on `run` and `orchestrate`. Stored in `AgentConfig.single_model`, prints a visible warning, and passes the override into the critic validation (`allow_same_family || single_model`). Recording it in the trace meta is the integrator's job (INTEGRATION.md). |

## What was deliberately NOT copied, and why

- **Neon / Hydrogen model names.** The Antigravity pairing does not
  transfer: in Antigravity 2.34.0 the Neon-verifier part silently
  downgrades to Hydrogen, and Neon is excluded from the Executor
  dropdown (verified Nov 21, 2026, Google AI Developers Forum). The
  harness copies the *discipline* (strong planner, cheap executor,
  different-family verifier) and resolves models from its own
  catalogue (`src/spec.rs`), never from Antigravity's names.
- **`/swarm` as a command.** Antigravity's `/swarm` has no harness
  equivalent; the native pattern is subagents (the existing `task`
  tool), one per independent track, with the coordinator judging
  results. This slice defines the swarm plan + ratio; the spawning
  wiring is a later step.
- **A picked default real model.** No Layer-1 model is chosen here —
  that is a user decision (design doc, decision 1). The out-of-the-box
  default is the scripted demo only, clearly labelled as having no
  model skill.
- **A picked MCP server / crate.** No MCP code exists in this slice;
  the `oah.toml` template carries one commented server slot only.
  MCP is build-order phase 3.
- **Blind trust in the verifier.** A same-family verifier is not
  silently accepted: it is rejected by default and, under
  `--single-model`, downgraded to advisory-only with a printed
  warning. A same-family verifier rubber-stamps; the harness says so.

## Known limits of this slice (honest, not hidden)

- **Tool-policy enforcement is at execution time, not at the
  definition level.** The planner/verifier registries block
  disallowed tools through the human-only gate (deny in
  non-interactive runs), and read-only phases get no subagents, but
  the model is still *offered* the full tool list in its request.
  Restricting the offered definitions needs an `Agent` change —
  INTEGRATION.md item 1.
- **Test evidence is the executor's completed run when no
  `[[checks]]` are configured.** When checks *are* configured,
  `oah orchestrate` runs `oah verify` and uses its result. Wiring the
  verify report (and the revert test) into the Ship gate as a matter
  of course is INTEGRATION.md item 3.
- **The verifier's verdict is textual.** `critic_passed` is derived
  from the verifier agent's final text containing `VERDICT: PASS` /
  `VERDICT: BLOCK`. A verifier that never utters a verdict yields
  `None` and the Ship gate blocks — fail-closed, by design.
- **No per-step cost display, no dollars-per-task gate** (phase 2),
  **no MCP** (phase 3), **no memory/KG** (phase 4), **no auto-eval**
  (phase 5), **no new trace spans** for plan/tool-selection/
  checkpoint. Those are later build-order phases.

## Later slices (stubs — other slices add their sections here)

### Token economics (stub)

Live per-step `$ spent / $ budget`, the dollars-per-task mechanical
gate, and `oah run --budget-usd X` as the one-line form of the
existing `AgentConfig` budgets. Builds on `src/pricing.rs` (unknown
price stays unknown, never $0).

### MCP (stub)

stdio MCP client in `src/tools/mcp.rs`; discovered MCP tools register
as `ToolDef`s through the same registry, so the human-only gate,
budgets, and trace spans apply with no second path. Discovery fails
closed: a server that cannot be described is not registered. One
server at a time to start — the user picks which.

### Memory + knowledge graph (stub)

From the user's Paper 1, "The Agent Graph": nodes are files,
decisions, checks, tools, runs; edges are *depends on*, *verifies*,
*used*. JSONL first (same format as sessions, no new dependency).
The loop queries the graph before planning and writes decisions +
check outcomes back after verify; compaction summarises *from* the
graph.

### Auto-evals (stub)

`oah run --eval`: grade the run's own trace with OpenAgentEval after
it finishes and append the score to the run outcome; a run that fails
its eval is reported as failed. The revert test counts as an eval.
No new eval framework — reuse OpenAgentEval.
