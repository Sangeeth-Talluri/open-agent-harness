# OpenAgentHarness

**A Rust agent harness for every major LLM — with the harness-engineering
safety practices the field is missing.**

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

`oah` runs an agent loop (model → tool calls → results → repeat) against
any major provider, and wraps it in the controls that keep an unattended
agent honest and bounded: **attempt limits and a circuit breaker, honest
checks that cannot pass vacuously, a revert test, a human-only boundary,
a spec gate, a cross-family critic, and hard token/cost budgets** — plus
OpenAgentEval-compatible traces for every run.

It is the fourth piece of a small open-source stack:

- [OpenAgentEval](https://github.com/Sangeeth-Talluri/open-agent-eval) — **evaluates** agents
- [OpenScrapeAgent](https://github.com/Sangeeth-Talluri/open-scrape-agent) — **gathers** the material
- [OpenSoftwareFactory](https://github.com/Sangeeth-Talluri/open-software-factory) — **builds** software with agents
- **OpenAgentHarness** — **runs** agents, against any model, with the guardrails on

Why another harness? We surveyed the field first
([docs/LANDSCAPE.md](docs/LANDSCAPE.md)): the practices that keep agents
honest are exactly the ones nobody ships — revert test **0 of 18**
open-source factories and **0 of 13** harnesses, honest checks **0 of
18**, an enforced human-only boundary **1 of 18**, numeric loop limits
**2 of 18**. [docs/GAPS.md](docs/GAPS.md) maps each gap to the feature
that closes it here.

## Install

**macOS / Linux — one line:**

```bash
curl -fsSL https://raw.githubusercontent.com/Sangeeth-Talluri/open-agent-harness/main/install.sh | sh
```

**Windows — one line (PowerShell):**

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://raw.githubusercontent.com/Sangeeth-Talluri/open-agent-harness/main/install.ps1 | iex"
```

The scripts download the latest release binary for your machine,
verify its SHA256 against the release's `SHA256SUMS`, and install
`oah` with no sudo/admin and no telemetry (to
`$HOME/.local/bin`, or `$env:LOCALAPPDATA\oah` on Windows).

**With Cargo:**

```bash
cargo install --git https://github.com/Sangeeth-Talluri/open-agent-harness
```

**From source:**

```bash
git clone https://github.com/Sangeeth-Talluri/open-agent-harness
cd open-agent-harness
cargo build --release          # binary lands in target/release/oah
```

**Supported platforms, honestly:** the v0.1.0 release ships a prebuilt
binary for **Linux x86_64**. macOS (Apple Silicon and Intel) and
Windows x86_64 binaries are produced by the project's release
workflow on each new version tag; until those assets land, macOS and
Windows users can install with `cargo install --git` or from source
above.

## Quickstart

```bash
# Give it a credential (any one provider is enough)
export ANTHROPIC_API_KEY=...          # or: oah auth login anthropic
oah doctor                            # check the setup

# Run a task
oah run "Find the TODO comments in src/ and summarise them by file"

# Ask the router which model it would pick (dry run — runs nothing)
oah route "Fix the bug in src/agent.rs"

# Keep working a task until a check passes (run-check-act cycles)
oah loop "make the test suite green" --check "cargo test"

# Watch a PR and fix its CI locally (never pushes — see the Loop bullet)
oah loop --watch-pr

# Interactive chat with a resumable JSONL session
oah chat

# Verify a change — honest checks, then the revert test
oah verify
oah verify --revert-test
oah verify --release-check        # three-section report: passed / failed / untested

# Orchestrate: planner -> executor -> verifier, phase gates to ship
oah orchestrate "Add a --json flag to oah models"
oah orchestrate --contract BUILD.md "Implement the contract"

# One model out of the box: no key, no account — the built-in demo
oah init                          # writes a working oah.toml (demo default)
oah run "say hi"                  # works on a fresh clone, scripted demo

# Auto-eval: grade the run's own trace with OpenAgentEval
oah run --eval "Find the TODO comments in src/"

# Memory + knowledge graph (Agent Graph paper schema)
oah memory search "cargo test failure"
oah graph file src/verify.rs
oah graph check                   # the paper's three invariants

# MCP: serve the built-in tools, or connect a server from oah.toml
oah mcp serve

# Skills: list the skills this project can load (SKILL.md discovery)
oah skills list
```

No API key handy? Run the scripted end-to-end demo — it drives the real
loop (tool use, then a token budget stops the run) against a fake
provider and exports a trace:

```bash
bash scripts/demo.sh
```

## Providers and auth

One provider trait, five wire formats, eighteen catalogue entries:

| Provider | Wire format | Auth |
|---|---|---|
| Anthropic | Messages API | API key · **OAuth (Claude subscription)** |
| OpenAI (`openai`, `openai-responses`) | Chat Completions · Responses | API key |
| OpenAI Codex (`openai-codex`) | Responses (Codex backend) | **OAuth (ChatGPT subscription)** |
| Google Gemini | generateContent | API key · **ADC** · OAuth (own client) |
| AWS Bedrock | Converse API | **AWS credential chain + SigV4** · Bedrock API key |
| Azure OpenAI | Chat Completions | API key · **Entra ID** (client creds / `az` CLI / managed identity) |
| Mistral, xAI, DeepSeek, Groq, Together, Fireworks, OpenRouter, Perplexity | Chat Completions | API key |
| Cohere | Cohere v2 chat | API key |
| Ollama | Chat Completions (local) | none needed |
| Custom | Chat Completions | `--base-url` + key |

Streaming is supported on the Anthropic and OpenAI Chat surfaces; other
providers use a documented single-response fallback. Full details —
resolution order, env vars, OAuth flows, the AWS chain, ADC — in
[docs/AUTH.md](docs/AUTH.md). `oah models` lists providers, models,
families, known prices, and auth status; `oah auth status` shows where
each credential comes from (never the secret).

## The harness-engineering features

- **Attempt limits + circuit breaker** — max steps, max consecutive
  failing steps, and a same-failure breaker (the same tool failure
  signature N times stops the run).
- **Budgets** — per-run token and cost caps, checked before tools run.
  Costs come from a published-price table; an unknown model's cost is
  reported as **unknown**, never as $0. A per-step spend ledger records
  every LLM call; the prospective gate refuses the next step before it
  runs when its projected cost would exceed the remaining budget, and
  refuses outright in cost-capped mode when the model's price is
  unknown. `print_outcome` prints `$ spent / $ budget` every run, and
  a budget stop lands a `spend_limit` event in the trace meta.
  Delegated (subagent) spend is logged per parent task and counts in
  the parent's totals.
- **Orchestrator** — `oah orchestrate` runs planner → executor →
  verifier with a build contract (result, inputs, constraints,
  ownership, proof) and phase gates spec → plan → build → test →
  review → ship. Phase-scoped tools (plan/review read-only) are
  enforced as a definition allowlist plus a registry second layer.
  Roles can be pinned per phase in `[orchestrator]`
  (`planner`/`executor`/`verifier`/`critic` as `<provider>:<model>`).
  With a swarm plan (`--swarm plan.json`, or a plan in the planner's
  own output) the build fans out: one worker subagent per track,
  run concurrently, then verifier agents over the workers' outputs
  feeding the same Ship gate. A checkpoint is written to the session
  file before every compaction.
  See [docs/ORCHESTRATOR.md](docs/ORCHESTRATOR.md).
- **MCP** — MCP client over stdio and streamable HTTP
  (`[[mcp.servers]]` in `oah.toml`: a `command`, or a `url` with an
  optional `bearer_env` naming the env var that holds the token):
  discovered tools register through the same registry, so the
  human-only gate, budgets, and trace spans apply with no second path.
  Discovery fails closed; a broken server warns and is skipped.
  No OAuth flow for MCP yet. `oah mcp serve` exposes the built-in
  tools over stdio. A browser is just another server — see
  "Browser access via Playwright MCP" in
  [docs/ORCHESTRATOR.md](docs/ORCHESTRATOR.md).
- **Skills** — a general `SKILL.md` system: skills are directories
  with a `SKILL.md` (frontmatter `name` + `description`, body =
  instructions), discovered from `./.oah/skills/`, `./skills/`, and
  `~/.config/oah/skills/` in that precedence order — the built-in
  `release-check` skill is discovered by the same mechanism. The
  system prompt carries only names + one-line descriptions; the
  `skill` tool loads a body on demand through the same gate and
  budgets, and each load is a trace span. `[skills]` in `oah.toml`
  can disable the system or allowlist names. A malformed `SKILL.md`
  warns and is skipped, never fails a run. `oah skills list` shows
  what was discovered and where from.
- **Model routing** — `[models]` in `oah.toml`: a `primary`, an
  optional `fallback`, and `escalate_after_failures = N`. After N
  consecutive *provider* errors the loop switches to the fallback
  for the rest of the run; a critic rejection records a switch that
  chat applies from the next turn. Switches are recorded in the
  session, the trace meta, and a per-model spend split in the run
  summary (unknown prices stay unknown per model). In `oah chat`,
  `/model <provider>:<model>` switches mid-session. The switching
  is failure-triggered only — not cost-based — and with no
  `[models]` section, behaviour is exactly as before.
- **Auto-decision (model router)** — `[models] mode = "router"`
  makes the harness pick the model itself: each task is classified
  deterministically (code / reasoning / quick / long-context /
  general — keyword signals, zero model calls) and scored against
  the candidate pool by capability tier, then known catalogue
  price, then context window. An optional
  `router_budget_per_task` caps the estimated cost per task, with
  an honest over-budget record when nothing fits. Every pick is
  recorded in the session and `trace.meta.model_decisions`, chat
  re-picks per turn (`/model` pins and is recorded as manual), and
  subagent delegations are routed per subtask. `oah route "<task>"`
  shows a pick without running anything. Unknown fit never outranks
  known fit; unknown prices are never treated as free. Manual mode
  is the default.
- **Lifecycle hooks** — the loop emits ten events (`run_started`,
  `run_finished`, `pre_tool`, `post_tool`, `pre_compaction`,
  `budget_warning`, `budget_stopped`, `eval_finished`,
  `model_switched`, `skill_loaded`), each recorded as a trace span
  so evals can grade them. `[[hooks]]` entries in `oah.toml` run a
  shell command per event with the event JSON on stdin; stdout is
  captured into the span. A failing or slow hook warns and never
  crashes the run — except a `pre_tool` hook exiting with code 2,
  which denies that tool call (the model sees the denial, the run
  continues).
- **Auto-evals** — `oah run --eval` grades the run's own trace with
  `oae replay` and exits 2 when the eval fails. When OpenAgentEval is
  not installed the verdict is an honest skip, never a fake grade.
- **Memory + knowledge graph** — token-overlap recall before planning
  (failures rank first) and a JSONL knowledge graph in the Agent Graph
  paper's schema. Every run records its trace and appends a memory;
  `oah graph check` verifies the paper's three invariants.
- **Honest checks** — `oah verify` runs your `[[checks]]` from
  `oah.toml`. A check must report how many items it checked; exiting 0
  with zero checked is a *vacuous pass* and fails. A canary self-test
  proves the machinery can fail things before any real check is trusted.
- **Revert test** — `oah verify --revert-test` reverts the change
  (uncommitted changes via `git stash`, or the last commit in a detached
  worktree), re-runs the checks, and requires at least one failure.
  Checks that pass without the change are not evidence for it.
- **Human-only list** — configurable actions the agent may never do
  alone (`git push`, `git merge`, `rm -rf`, `terraform destroy`, …),
  enforced in the tool layer: denied non-interactively, asked about
  interactively, allowed only with an explicit `--approve-all`.
- **Spec gate** — with `require_spec`, a run refuses to start without a
  spec; a provided spec governs the run via the system prompt.
- **Cross-family critic** — an optional second-model review (advisory or
  blocking). Startup **refuses** a critic from the builder's own model
  family — including routed models (a Bedrock/OpenRouter Claude is still
  family `anthropic`) — unless explicitly overridden.
- **Context compaction with subagent caps** — deterministic extractive
  compaction (tools used, files touched, commands run) at a configurable
  context cap; subagents spawned via the `task` tool get a smaller cap,
  their own step limit, and a nested trace.
- **Agent teams** — `[team] enabled = true` gives a session a
  persistent team of named agents (own model per agent: pin >
  router > session; own budgets; own transcript): a persisted
  mailbox per agent (note / ask / follow-up / stop, delivered at
  step boundaries), a shared blackboard (`context` tool), a task
  board with claim/complete/block, and a lead `team` tool
  (spawn / message / ask / board / context / status / stop). In
  `oah chat`: `/agents`, `/focus <name>`, `/ask <name> <q>`,
  `/board`, `/teamstop <name>`; after a session, `oah agents
  --session <file>` inspects the team from its files. In a git
  repo each agent works in its own worktree on an
  `oah-team/<name>` branch (never auto-merged or pushed);
  `oah agents --clean` removes finished worktrees, refusing
  dirty ones. At spawn, every agent gets a **three-pillars
  provisioning record** (access: its tool allowlist, the
  human-only list in force, its workspace/branch, its budgets;
  knowledge: the memory recall for its task — an explicit empty
  list when recall found nothing — the blackboard keys, its
  skills; tools: its final tool list by origin, with counts),
  stored on its roster entry, emitted as a trace event, and
  rendered compactly into its own system prompt so it can see
  its scope. `oah agents --provision <name>` (or `/agents
  <name>` in chat) shows the full record. Example:

  ```toml
  [team]
  enabled = true
  max_agents = 8
  default_agent_budget_tokens = 50000
  # worktrees = true   # per-agent git worktrees (default on in a git repo)
  ```
- **Loop** — `oah loop "<task>" --check "<command>"` runs
  run-check-act cycles: one agent run per cycle, the check after
  each, and the check's failing output (tail-capped) fed into
  the next cycle's prompt, until the check passes. Stops are
  honest and named: max cycles (`--max-cycles`, or `[loop]
  max_cycles`), the loop's *total* budget (one budget across
  all cycles — each cycle's agent is built with what remains),
  a check that cannot run at all, a cycle error, and the
  human-only block: a cycle denied a human-only action (e.g.
  `git push`) with the check still failing ends the loop with
  "fix prepared, blocked on a human-only action: …" — it never
  retries around the gate. `oah loop --watch-pr [<n>]` is the
  PR/CI recipe: the check is `gh pr checks <n>`, the task
  defaults to fixing the failing CI locally, and the loop never
  pushes — a ready fix surfaces as the human-only block,
  telling you it needs your push. Every cycle writes its own
  session segment and trace under one loop id, and a summary
  prints per-cycle outcomes, spend, and the final state.
- **Sessions** — JSONL session files (pi-style), resumable with
  `--resume`.
- **Traces** — every run exports an
  [OpenAgentEval](https://github.com/Sangeeth-Talluri/open-agent-eval)
  canonical trace. Verified against the real thing:

  ```
  $ oae replay --traces trace.json --dataset tasks.jsonl \
      --evaluators contains,tool_called,max_steps,loop_detection
  resolved: 100% (1/1 runs, 1 tasks)
    contains: 1/1 passed · max_steps: 1/1 passed · loop_detection: 1/1 passed
  ```

## Configuration

`oah.toml` in the working directory (or `~/.config/oah/config.toml`):

```toml
provider = "anthropic"
model = "claude-sonnet-4-5"
max_steps = 50
token_budget = 200000
require_spec = true
human_only_extra = ["make deploy"]

[critic]
provider = "openai"
model = "gpt-5"
blocking = false

[eval]
auto_eval = false
# oae_path = "/path/to/open-agent-eval"  # or set OAH_OAE_PATH

[skills]
enabled = true
allowlist = ["release-check"]   # optional; absent = all discovered

[models]
primary = "anthropic:claude-sonnet-4-5"
fallback = "openai:gpt-5"
escalate_after_failures = 2     # switch after 2 provider errors in a row
# Auto-decision: let the harness pick the model per task instead.
# mode = "router"
# candidates = ["anthropic:claude-sonnet-4-5", "anthropic:claude-haiku-4-5", "openai:gpt-5-mini"]
# router_budget_per_task = 0.05

[[hooks]]
event = "pre_tool"
command = "./scripts/guard.sh"  # exit 2 denies the tool call
timeout_secs = 5

[[mcp.servers]]
name = "filesystem"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]

[[checks]]
name = "tests"
command = "cargo test"
min_checked = 1
```

## Honest limits

- **No real model calls were made while building this.** No API keys
  exist in the development environment. Provider adapters are verified
  against local mock HTTP servers (wire formats, streaming parsers,
  SigV4 against AWS's documented test vector, OAuth refresh, ADC
  exchange), and the loop against a scripted fake provider. That
  verifies *plumbing*, not model skill — expect the first live runs to
  teach us things mocks cannot. The same applies to the orchestrator
  phases: roles, gates, budgets, MCP, evals, memory, and the graph are
  all exercised against the scripted provider and mock servers; no live
  model has run them yet.
- **Not a sandbox.** Tools run with your permissions. The human-only
  gate is a policy boundary, not OS isolation — run untrusted tasks in
  a container or VM. Hooks are your own shell commands and run with
  your permissions too; the harness only bounds them (timeout, output
  cap, `pre_tool` deny).
- **Model switching is failure-triggered only.** It switches on
  provider errors or a critic rejection — it does not move a run
  mid-flight by cost, and subagents do not inherit a mid-run
  switch. Up-front selection is the separate, opt-in router: a
  keyword heuristic over the task text with curated tiers for
  catalogue models only, static catalogue prices, and no
  live-cost learning yet (see docs/ORCHESTRATOR.md).
- **Compaction is extractive by default** — deterministic, cannot
  hallucinate, but less rich than a model-written summary. Opt in
  with `[compaction] mode = "model"`: the run's own model writes
  the summary under an output cap, the call is ledgered, the
  summary is marked model-written in the context, and any failure
  falls back to extractive for that compaction (recorded, never
  silent).
- **Azure streaming** is not implemented; Azure uses the documented
  single-response path. (Bedrock ConverseStream and Responses-API
  streaming are implemented and mock-tested.)
- **No CI workflow yet**: the maintainer's `gh` token lacks the
  `workflow` scope, so `.github/workflows` cannot be pushed from here —
  the same known blocker as the sister repos. `cargo test` is the gate;
  221 tests pass locally (174 unit + 47 integration, 1 ignored).

## Development

```bash
cargo test            # 221 tests: loop, tools, gate, verify, providers (mock), auth, SigV4, orchestrator, economics, MCP, memory/graph, evals, skills, routing, router, hooks
cargo run --example demo
```

Contributions welcome — see [CONTRIBUTING.md](CONTRIBUTING.md). The
design research behind this project lives in
[docs/LANDSCAPE.md](docs/LANDSCAPE.md) and [docs/research/](docs/research/).

## License

MIT — see [LICENSE](LICENSE).
