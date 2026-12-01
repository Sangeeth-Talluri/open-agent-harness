# INTEGRATION.md — changes this slice needs in files it does not own

This slice (orchestrator: roles, build contract, swarm, phase gates,
tool policy, one-model default) was built under a file-ownership rule:
it may edit `src/orchestrator.rs` (new), `src/main.rs`,
`src/agent.rs` (only the `single_model` field on `AgentConfig`),
`docs/ORCHESTRATOR.md` (new), `tests/orchestrator.rs` (new),
`examples/demo-orchestrate.json` (new), and `src/lib.rs` (only adding
`pub mod orchestrator;`). Everything below needs a change in another
file and is left for the coordinator/integrator. Do not make these
edits as drive-by changes inside another slice.

## 1. Phase-filtered tool definitions in the agent loop (def-level enforcement)

**File:** `src/agent.rs`, in `Agent::tool_defs()` (currently ~line 225).

**Why:** this slice enforces the phase tool policy at *execution*
time: `oah orchestrate` builds per-phase registries that put every
disallowed tool on the human-only list, so a planner calling `write`
gets a denial back as a tool error, and read-only phases get no
subagents (`enable_subagents = false`). But the model is still
*offered* the full tool list in its `ChatRequest`. A model that never
tries a disallowed tool is fine; a model that tries one wastes a step
on a denial instead of never seeing the tool.

**Exact change:** add an allowlist to `AgentConfig`, and filter in
`tool_defs()`:

```rust
// src/agent.rs — AgentConfig: add
pub tool_allowlist: Option<Vec<String>>,

// src/agent.rs — Default: add
tool_allowlist: None,

// src/agent.rs — Agent::tool_defs(): after building `defs`, add
if let Some(allowed) = &self.config.tool_allowlist {
    defs.retain(|d| allowed.iter().any(|a| a == &d.name));
}
```

**Caller change (in `src/main.rs`, `phase_agent()`):** set
`cfg.tool_allowlist = Some(ToolPolicy::allowed_tools(phase).iter().map(|s| s.to_string()).collect())`
for the planner/verifier agents (and keep `None` for the executor).
Once this lands, the per-phase human-only-list trick in
`phase_registry()` can be dropped, and the denial wording stops
saying "human-only" for what is really a phase-policy refusal.

**Anchor text in `src/agent.rs`:** `fn tool_defs(&self) -> Vec<ToolDef> {`.

## 2. Checkpoint persistence in the session file

**File:** `src/session.rs`, enum `SessionEvent`, plus one call site in
`src/agent.rs` (compaction block).

**Why:** `Checkpoint` (`src/orchestrator.rs`) is built and printed by
`oah orchestrate`, but it is not persisted. The design doc requires
it written *before* every compaction, so a compacted session can
still answer "where were we?".

**Exact change:**

```rust
// src/session.rs — SessionEvent: add a variant
Checkpoint {
    checkpoint: crate::orchestrator::Checkpoint,
},

// src/agent.rs — in `Agent::run`, just before the compaction block
// (`if (context_tokens as f64) > ...`), write the checkpoint built
// from the current run state (goal = first user message, owned paths
// = files touched so far, test results = verify outcomes so far).
// The compaction span already written there is the model for it:
// build a `SessionEvent::Checkpoint { checkpoint }` and
// `w.write_event(&...)` on the session writer when present.
```

Note the layering: `session.rs` importing `orchestrator.rs` is fine
(both are crate modules); if the coordinator prefers no cross-module
type in the event enum, inline the five checkpoint fields into the
variant instead and keep `Checkpoint::from_json` as the conversion.

**Anchor text in `src/session.rs`:** `pub enum SessionEvent {`.

## 3. Record `single_model` in the trace meta

**File:** `src/agent.rs`, in `Agent::run` where the trace builder is
seeded (`builder.trace.meta["provider"] = ...`).

**Why:** the task states this is the integrator's job: `--single-model`
is stored in `AgentConfig.single_model` and printed as a warning by
the CLI, but nothing records it in the exported trace. A graded trace
must show the run was single-model, or a same-family critic looks
independent when it was not.

**Exact change:**

```rust
// src/agent.rs — next to the existing meta lines in `Agent::run`:
builder.trace.meta["single_model"] = json!(self.config.single_model);
```

**Anchor text in `src/agent.rs`:** `builder.trace.meta["provider"] = json!(self.provider.id());`.

## 4. Wire `oah verify` into the Test-phase gate as a matter of course

**Files:** `src/main.rs` (`cmd_orchestrate`, Test phase) and
`src/verify.rs` (no change needed, only a caller).

**Why:** today `cmd_orchestrate` runs `verify::verify` only when
`[[checks]]` are configured; with no checks configured, Test evidence
is the executor's completed run. That is honest and labelled, but it
means a repo with no checks ships on executor completion alone.

**Exact change:** in `cmd_orchestrate`, when `cfg.checks` is empty,
treat `verify_passed` as `false` with a printed note — *except* in
explicit demo mode (`--provider fake` with the built-in demo script),
where there is nothing real to verify — OR add a default check set
(e.g. `cargo test`) when the working directory is a Rust repo. The
coordinator should pick one; do not silently pass Test with no
evidence. Also consider running the revert test (`verify::revert_test`)
as the Ship-gate evidence instead of plain `verify`, per the design
doc ("the revert test counts as an eval").

**Anchor text in `src/main.rs`:** `// 5. Test phase — honest checks when configured`.

## 5. Per-role provider/model in config (optional, later slice)

**File:** `src/config.rs`, struct `Config`.

**Why:** `resolve_roles()` currently takes the default provider/model
plus an optional explicit verifier. There is no `[orchestrator]`
config section yet, so per-role models (e.g. a cheaper executor)
can only be passed by a future CLI flag, not from `oah.toml`.

**Exact change (when a later slice wants it):**

```toml
# oah.toml
[orchestrator]
planner_model = "claude-opus-4-5"
executor_model = "claude-sonnet-4-5"
verifier_provider = "openai"
verifier_model = "gpt-5"
```

with matching `Option<String>` fields on `Config` and a call to
`resolve_roles()` in `cmd_orchestrate` using them. Do not invent
model names: the user picks the Layer-1 model first (design doc,
decision 1).

## 6. Swarm spawning (one subagent per track)

**Files:** `src/main.rs` (`cmd_orchestrate`, Build phase) and possibly
`src/agent.rs` (subagent spawning is already there via the `task` tool).

**Why:** this slice defines `SwarmPlan`/`Track` and the verifier
ratio, but `oah orchestrate` runs a single executor agent. Parallel
execution means one executor per track, each with its owned files,
posting results to the shared plan, with overlapping edits kept
sequential. The mechanism exists (`task` subagents, 100k context cap,
depth limit); the orchestration (fan-out, collect, judge) does not.

**Exact change:** in `cmd_orchestrate`, when a `--swarm <file>` plan
is supplied, run one executor agent per track (sharing the provider,
each with a `tool_allowlist` limited to its owned files once item 1
lands — file-scoping needs a further `ToolRegistry` change), then run
the verifier over the merged result. Keep the single-executor path as
the default for small tasks ("add workers only for useful parallel
work").
