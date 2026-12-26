# The gaps this harness closes

Each gap below was found in the field survey ([LANDSCAPE.md](LANDSCAPE.md))
and is mapped to the feature that closes it in OpenAgentHarness, with the
code that implements it. "Implemented" means compiled and covered by the
test suite (`cargo test`) or exercised by the scripted demo — not just
documented.

## 1. No revert test anywhere — 0 of 18 factories, 0 of 13 harnesses

**Gap.** No open-source project reverts the agent's change and re-runs the
checks to reject changes whose checks pass without the change.

**Closed by** `oah verify --revert-test` (`src/verify.rs`): runs the
configured checks on the current tree (baseline must pass), reverts the
change — uncommitted changes via `git stash --include-untracked`, or the
last commit via a detached worktree at `HEAD~1` — re-runs the checks, and
requires at least one to fail. The tree is restored afterwards, and a
failed restore is reported loudly. Covered by an integration-style unit
test that builds a real temp git repo.

## 2. Honest checks — 0 of 18 in the Cowork sense

**Gap.** Checks that can pass while checking nothing stay green forever;
nobody requires checked-counts or fail-on-purpose tests.

**Closed by** the check runner in `src/verify.rs`: every check must
report how many items it checked (`checked: N`, or common test-runner
formats like `running N tests` / `N passed`); exiting 0 below the
configured minimum is a **vacuous pass and is reported as a failure**.
`oah verify` first runs a **canary self-test** — a failing command and a
vacuous pass must both be reported as failures, or verification itself is
declared broken. Checks may also declare an `expect_fail_command`
deliberate-fault canary.

## 3. No human-only boundary — 1 of 18 factories; pi has no permission system at all

**Gap.** Pushes, merges, deletes, deploys are just tool calls the model
may make unprompted. Approval pop-ups exist in some tools, but a
configurable *never-do-autonomously* list does not.

**Closed by** the tool-layer gate (`src/tools.rs`): a configurable
human-only list (defaults include `git push`, `git merge`,
`git reset --hard`, `rm -rf`, `terraform destroy`, `kubectl delete`,
`drop table`, …) matched against every tool call before execution.
Non-interactive runs deny by default; interactive runs ask; `--approve-all`
is an explicit, visible opt-in. Denials are returned to the model as tool
errors and recorded in the trace.

## 4. Cross-family critic — an invariant nowhere

**Gap.** "Reviewer" setups routinely run the same model family as the
builder, or collapse to it with one config line. Self-evaluation is
reliably lenient.

**Closed by** the critic hook (`src/agent.rs`): an optional second-model
review at the end of a run (advisory, or blocking on `VERDICT: BLOCK`),
and `validate_critic` — configuration is **refused at startup** when
builder and critic resolve to the same model family, including routed
models (a Bedrock or OpenRouter Claude is still family `anthropic`).
Overriding requires an explicit `allow_same_family` flag.

## 5. No numeric loop limits or budgets in daily-driver harnesses — 1 of 13

**Gap.** Pi's core loop is `while (true)`; usage is displayed, never
enforced. Only SWE-agent documents hard limits.

**Closed by** `AgentConfig` (`src/agent.rs`): `max_steps`,
`max_consecutive_errors`, a same-failure circuit breaker (the same tool
failure signature occurring N times stops the run), a
degenerate-output breaker (`max_same_output`, default 3, 0 disables:
the same tool call returning identical output N times in a row,
success or failure, stops the run; a different call or changed
output resets the count), and per-run **token and cost budgets** that stop the loop *before* the next
tool executes. Every stop reason is recorded in the session and trace.

## 6. Auth is fragmented — OAuth here, keys there, cloud chains almost nowhere

**Gap.** Only Codex and Gemini CLI make OAuth the primary path; only
OpenCode treats OAuth, API keys, and ambient cloud credentials as equals.

**Closed by** the credential-resolution chain (`src/auth.rs`,
`src/cloud.rs`, [AUTH.md](AUTH.md)): config → provider env vars →
0600 credential store → provider mechanisms. OAuth 2.0 + PKCE for
Anthropic and Codex-style OpenAI login (plus bring-your-own-client Google
OAuth), automatic token refresh, the full AWS chain (env → shared files →
SSO cache → IMDS) with a from-scratch SigV4 signer (verified against
AWS's documented test vector), Azure Entra ID (client credentials /
Azure CLI / managed identity), and Google ADC (authorized-user and
service-account flows). `oah auth login|status|list|logout|set-key`
manages it all; secrets are never printed.

## 7. Provider breadth without a unified accounting model

**Gap.** Harnesses typically hard-wire one or two providers; cost is
tracked per-provider or not at all, and unknown prices silently become
$0.00 in reports.

**Closed by** one provider trait (`src/provider.rs`) with 18 catalogue
entries and five wire formats (Anthropic Messages, OpenAI Chat
Completions, OpenAI Responses, Gemini generateContent, Cohere v2,
Bedrock Converse), streaming where the API supports it, and a price table
(`src/pricing.rs`) where an unknown model reports cost as **unknown** —
never zero. Traces export the same rule (`meta.cost_unknown`).

## 8. No eval-ready trace export

**Gap.** Runs end in transcripts a human can read but no evaluator can
grade.

**Closed by** trace export (`src/trace.rs`) in OpenAgentEval's canonical
format: every run produces a JSON trace (llm/tool/agent spans, tokens,
cost, errors, stop status) that `oae replay` grades directly — verified
against the real `oae` CLI (see README).

## 9. Spec gate — 2 of 18 factories

**Gap.** Agents start coding with no written spec: what the change does,
how success is known, what must not break.

**Closed by** the spec gate (`src/agent.rs` + `oah run --spec`): with
`require_spec` set, the loop refuses to start without a spec; a provided
spec is injected into the system prompt as a governing contract.

## 10. Subagent context is unbounded

**Gap.** Subagent fan-out multiplies spend; children inherit the parent's
whole context economics.

**Closed by** subagent caps (`src/agent.rs`): the `task` tool spawns a
child run with its own step cap and a **smaller context cap**
(default 100k vs the parent's 200k), a max depth of 1 by default, and a
trace that nests inside the parent's tool span.

## 11. No orchestrator: one loop, no roles, no economics, no memory

**Gap.** The loop is a single model doing everything: no planner /
executor / verifier split, no build contract, no phase gates, no
per-step spend accounting, no dollars-per-task gate, no MCP tools, no
auto-eval after a run, no memory of earlier runs, no knowledge graph
of what the system knows about its own operation. Each of those is a
separate subsystem in most harnesses — or absent entirely.

**Closed by** the unified loop (design: `docs/plans/unified-loop-orchestrator.md`;
map: `docs/ORCHESTRATOR.md`), built Dec 1, 2026:

- Roles + build contract + phase gates (`src/orchestrator.rs`,
  `oah orchestrate`): planner → executor → verifier, spec → plan →
  build → test → review → ship, with a Ship gate that requires
  verify + critic evidence.
- Token economics (`src/economics.rs`): per-step ledger, the
  prospective dollars-per-task gate (refuses before tools run),
  delegation log, spend-limit observability in trace meta.
- MCP (`src/tools/mcp.rs`, `src/tools/mcp_server.rs`): stdio client
  and server through the same registry, gate, and budgets.
- Code mode (`skills/release-check/SKILL.md`, `oah verify
  --release-check`): passed / failed / untested, never an unrun
  check described as passed.
- Auto-evals (`src/eval.rs`, `oah run --eval`): the run's own trace
  graded by `oae replay`; a failed eval fails the run; an absent
  evaluator is an honest skip.
- Memory + knowledge graph (`src/memory.rs`, `src/graph.rs`): recall
  before planning, deterministic extraction into the Agent Graph
  paper's schema, the three invariants checked by `oah graph check`.
- One model out of the box (`oah init`, the built-in demo): a fresh
  clone runs with no key, no account, clearly labelled scripted.

Still open (documented in `docs/ORCHESTRATOR.md`): swarm fan-out,
per-role models in config, keep-warm enforcement, and live-model
verification — no real model calls were made while building this.

## 12. Prompt caching parsed but never requested

**Gap.** The harness read cache-token usage and priced cache reads,
but never set a cache breakpoint — so on the explicit-breakpoint
API every turn of every run paid full input price for the entire
resent prefix. The caching literature puts deliberate placement at
roughly 40–80% of agent API cost.

**Closed by** the Anthropic adapter (`src/providers/anthropic.rs`):
breakpoints on the last system block, the last tool definition,
and the last block of the last message (the rolling conversation
breakpoint). `prompt_cache = false` restores the previous wire
shape exactly. Automatic-caching providers (OpenAI, Gemini) needed
no change; their cache usage was already parsed and priced.

## 13. No file checkpoint / rewind

**Gap.** Sessions could resume, but a user could not undo a run's
file edits without git. The leading interactive harnesses snapshot
files per turn and offer rewind as a headline feature.

**Closed by** `src/checkpoints.rs`: a checkpoint opens before each
run / chat turn; the tool layer snapshots a file's pre-edit bytes
on first touch (bounded: 5 MB per file, 200 files, 20 checkpoints
kept). `oah rewind` and chat `/rewind` restore files and, in chat,
truncate the conversation (recorded as a session event, so resume
replays the truncated history). A restore refuses the whole
checkpoint if any recorded path escapes its root — a tampered
manifest is not a write-anywhere primitive. Shell-command changes
are not tracked; that limit is printed by every rewind.

## 14. No OS sandbox for shell commands

**Gap.** The gate decided *whether* a command runs; nothing
bounded *what it could touch* if it did. Production write-ups put
sandboxed per-task environments in the build-first tier, with the
sandbox and the approval policy as orthogonal axes.

**Closed by** `src/sandbox.rs`: `[sandbox] mode = "workspace"`
(or `--sandbox workspace`) wraps `bash` commands in bubblewrap
(Linux: filesystem read-only except the workspace, `/tmp`, and
configured extra roots; network namespace unshared unless
enabled) or a generated Seatbelt profile via a hardcoded
`/usr/bin/sandbox-exec` (macOS). Fail-closed: a requested sandbox
with no available backend refuses the command rather than running
it bare. An unknown mode in config is a startup error, never a
silent "off".

## 15. Declared scope reported, not enforced

**Gap.** The surgical partition reported *after* a build that the
agent had written outside its declared ownership. A sensor without
a control repeats the mistake on the next run.

**Closed by** tool-layer enforcement (`src/tools.rs`): when
ownership is declared — `oah run --scope <glob>` (repeatable) or
an orchestrate build contract (contract ownership ∪ swarm track
files, applied to the build registry only) — `write`/`edit`
outside it are refused before they run, with the target resolved
and lexically normalized so `..` traversal cannot slip past. The
post-hoc partition remains as the sensor over the same patterns.

## 16. No plan mode outside orchestrate

**Gap.** Orchestrate had a read-only plan *phase*, but a plain run
or chat turn could not be made plan-first; the leading tools all
ship plan mode as a standard permission mode.

**Closed by** `oah run --plan` and chat `/plan`
(`AgentConfig::plan_mode`): the read-only tools are the only ones
offered (definition allowlist), the plan registry adds every other
tool to the human-only list (registry layer), and the loop itself
refuses any non-read-only call (loop layer — the layer that also
covers interactive sessions, where the registry would only ask).
The system prompt asks for a plan; the run changes nothing.

## What is deliberately not claimed

- **Full sandboxing.** The sandbox covers the `bash` tool only,
  and only when opted in. The harness's own file tools run
  in-process (bounded by the gate, write-scope enforcement, and
  checkpoints), MCP servers and user hooks are separate processes
  outside it, and there is no Windows backend yet — workspace mode
  fails closed there. For genuinely untrusted tasks, a container
  or VM is still the right boundary.
- **Model-based compaction summaries as the default.** Compaction
  defaults to deterministic and extractive (tools used, files touched,
  commands run) — it cannot hallucinate, but it is less rich. A
  model-written summary is available as an explicit opt-in
  (`[compaction] mode = "model"`, output-capped and ledgered, with
  an extractive fallback on any failure); it is never the silent
  default. The trade-off is documented in the README.
- **Live model verification.** No API keys exist in the development
  environment, so provider adapters are verified against mock servers
  and the loop against a scripted fake provider. That verifies plumbing,
  not model skill — the same honesty rule the rest of the stack uses.
