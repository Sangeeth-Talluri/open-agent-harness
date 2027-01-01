<p align="center">
  <img src="assets/logo.png" alt="OpenAgentHarness logo" width="180">
</p>

<h1 align="center">OpenAgentHarness</h1>

<p align="center">
  <strong>The agent harness that learns.</strong><br>
  Memory · Lessons · Outcome-fed routing.<br>
  <em>A Rust AI coding-agent harness with memory and lessons that only stick
  after a later run confirms them — by Sangeeth Talluri.</em>
</p>

<p align="center">
  <a href="https://github.com/Sangeeth-Talluri/open-agent-harness/releases"><img src="https://img.shields.io/github/v/release/Sangeeth-Talluri/open-agent-harness" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-yellow.svg" alt="License: MIT"></a>
  <a href="https://github.com/Sangeeth-Talluri/open-agent-harness/actions/workflows/release.yml"><img src="https://github.com/Sangeeth-Talluri/open-agent-harness/actions/workflows/release.yml/badge.svg" alt="Release workflow"></a>
  <a href="https://github.com/Sangeeth-Talluri/open-agent-harness/stargazers"><img src="https://img.shields.io/github/stars/Sangeeth-Talluri/open-agent-harness" alt="GitHub stars"></a>
</p>

`oah` is a single-binary Rust harness that runs an agent loop (model →
tool calls → results → repeat) against any major LLM provider — and
remembers what happened. Every run feeds three learning loops: a
**memory** of past work, **lessons** that are only trusted once a later
run confirms them, and **outcome-fed routing** that picks models by
their measured track record on each kind of task. Around the loop sit
the controls that keep an unattended agent honest and bounded: checks
that cannot pass vacuously, a revert test, a human-only boundary for
actions an agent may never do alone, hard token/cost budgets, and a
knowledge graph that records what was decided, built, and verified.

## Why it's different

- **Three learning loops** — memory recall across sessions; a lessons
  loop where a lesson starts as a *candidate* and is only injected
  into future prompts after confirming evidence from a later run
  (gate-denial lessons never self-promote); and a model router whose
  picks are adjusted by per-model, per-task-class outcome records —
  with the evidence quoted in every decision.
- **Honest checks** — a check that reports zero items checked is a
  *vacuous pass* and fails; a canary self-test proves the machinery
  can fail things before any real check is trusted; the revert test
  requires at least one check to fail without the change.
- **A human-only gate that survived an evasion attempt** — actions
  like `git push` are denied in the tool layer. Live testing found a
  wrapper-based evasion (the command re-issued as data through
  another tool); the matcher now normalizes separators, and
  adversarial re-runs are all denied. The full record is in
  [docs/live-verification-2026-12-03.md](docs/live-verification-2026-12-03.md).
- **Ecosystem discovery** — the MCP servers you already configured
  for other tools (Claude, GitHub Copilot, Codex, Cursor config
  formats) are picked up automatically at every run/chat start —
  no manual step, nothing written to your config — and
  `oah discover` reports them, with `--import` to make them
  permanent in `oah.toml`. Secrets are never copied (env-var name
  references only). Skills are discovered the same way, and
  `AGENTS.md` loads as project instructions.
- **Two-axis review** — orchestrate's review phase runs two separate
  fresh-context reviewers, Standards and Spec, reported side by side
  and never merged; the ship gate requires both.
- **The Agent Graph** — every run, verdict, discovery, and lesson
  lands in a JSONL knowledge graph with checkable invariants, so
  "what did the harness change about itself, and which failures
  caused it" is one query.
- **A built-in code index** — inside any Git repo, the harness
  parses the code itself (tree-sitter; Rust, Python, JS/TS, Go,
  Java): symbols, call sites, imports, dependencies, routes and
  outbound HTTP calls, refreshed incrementally by content hash.
  The agent orients with a ranked, budgeted `code_map` instead of
  reading files blindly, and checks blast radius with
  `code_search` / `code_deps` — no external indexer to configure.
  See [docs/CODE-INDEX.md](docs/CODE-INDEX.md).
- **Human waits** — when a step is blocked on something only a
  human can do — the classic case is a CLI refusing to run
  until you sign in (`Reauthentication failed. cannot prompt
  during non-interactive execution. Please run: gcloud auth
  login`) — the harness detects it instead of treating it as an
  ordinary failure. In chat it pauses with a panel naming the
  exact action; press Enter when done and the original command
  is retried automatically, or skip the step, or abort. In
  `run` / `loop` / `orchestrate` the run ends as
  **`waiting_human`** — recorded in the session, the artifacts,
  and the outcomes ledger with the blocked command and the
  action — and resuming the session surfaces the action and
  retries on confirmation. The harness never runs the login
  itself and never sees a password or token.
  See [docs/HUMAN-WAITS.md](docs/HUMAN-WAITS.md).
- **Autonomous mode** — `oah auto "<task>"` runs until done:
  the harness plans the task as a graph of tracks, spawns
  parallel worker subagents over the ready frontier, retries
  failed tracks with changed approaches, replans from
  verification gaps, and verifies completion against evidence
  (a `--check` command, your `[[checks]]`, or a fresh-context
  verifier) — never on the lead's say-so. It stops only for
  three honest reasons: verified completion, a genuine human
  block (`waiting_human`, resumable with `oah auto --resume`),
  or a configured cap (rounds / attempts / budget / wall
  clock), which ends the run NOT complete and says which cap.
  See [docs/AUTONOMOUS.md](docs/AUTONOMOUS.md).
- **Gemini 4 ready, with real cost metering** — the catalogue
  and pricing table carry the Gemini 4 family (Hydrogen, Neon,
  Carbon) and current Flash tiers at published list prices, so
  run costs are metered, not "unknown". Thinking level follows
  the task class — quick work thinks `low`, code and reasoning
  think `high`, `xhigh` only on escalation — instead of silently
  inheriting a model's expensive default, and run summaries
  report the prompt-cache hit rate beside the dollars saved.
- **Lean runs (opt-in)** — for models strong enough to need
  less scaffolding: a lean prompt profile (`--lean`) that
  replaces the assembled system prompt with one ~200-word
  descriptive prompt, a bash-only mode (`--bash-only`) that
  offers the shell as the only tool, a session scratchpad
  (`--scratchpad`) the model keeps and rewrites itself, and
  model-managed context (`--self-manage`): a per-step context
  meter plus a `prune_context` tool so the model drops stale
  tool output itself instead of waiting for compaction.
  Protections — gate, sandbox, budgets — are unchanged.
  See [docs/LEAN.md](docs/LEAN.md).

## Quick start

```bash
# Install (macOS / Linux, one line)
curl -fsSL https://raw.githubusercontent.com/Sangeeth-Talluri/open-agent-harness/main/install.sh | sh

# Zero-cost first run: Gemini 4 Hydrogen has a free tier.
# Get a key from Google AI Studio, then:
export GEMINI_API_KEY=<your key>
oah run --provider gemini --model gemini-4-hydrogen \
  "Find the TODO comments in src/ and summarise them by file"

# Or connect any other provider (OAuth or API key; any one is enough)
oah auth login anthropic        # or gemini, openai-codex, ...

# First run on your configured provider
oah run "Find the TODO comments in src/ and summarise them by file"

# See the interface without running anything
oah ui preview
```

No credential handy? `oah init` writes a config with a built-in
scripted demo provider, so a fresh clone runs end to end with no key.

**Which Gemini model?** `gemini-4-hydrogen` is the free-tier
everyday model and the zero-cost way in. For serious coding-agent
work, `gemini-4-neon` is the recommended step up; reserve
`gemini-4-carbon` for the hardest long-horizon tasks.
`gemini-3.5-flash-lite` stays the cheap tier for judges, routers,
and verifiers. One honest warning: on Google's free tier, your
prompts and outputs may be used to improve Google's products —
use a paid tier (or another provider) for anything sensitive.
Thinking level is set from the task class automatically, so a
quick task never silently pays for `high` thinking.

Gemini is not the only $0 route: Groq, OpenRouter's `:free`
models, and SambaNova all have no-card free tiers wired into
the catalogue. [docs/FREE-PROVIDERS.md](docs/FREE-PROVIDERS.md)
ranks them with allowances, privacy/training warnings, and
setup steps.

## What it looks like

Rich rendering is a TTY-only dress over the same facts — piped
output stays plain and parseable. From `oah ui preview` and
`oah map show`:

```
╭── oah · OpenAgentHarness ──────────────────────────────╮
│ model    anthropic / claude-sonnet-4-5                  │
│ tools    24 (9 external)                                │
│ skills   8 discovered                                   │
╰─────────────────────────────────────────────────────────╯

◆ map 'launch' — destination:
  ship the payments rework
├─ ✓ decisions so far (1) — generated from closed tickets
│  └─ which queue should jobs use?
│     → durable queue
├─ ● frontier (1 claimable)
│  └─ [task · HITL] pick the retry policy
├─ ○ blocked (1)
│  └─ wire the dead-letter alert — waiting on a decision ticket
├─ ░ fog (1) — too fuzzy to schedule, sharpen into tickets
└─ ⊘ out of scope (1) — never on the frontier
```

The full design language is in [docs/UI.md](docs/UI.md).

## Artifacts, diagrams, stats

Every completed run leaves something a human can open:

- **Artifacts** — `oah artifacts` lists the bundle each run
  leaves in the data dir; `oah artifacts show <id>` opens one:
  a self-contained `report.html` (no external assets, all run
  content escaped) and `report.md` with the task, the router's
  model decisions and their reasons, the step timeline, checks,
  review verdicts, tokens and cost (unknown stays "unknown"),
  and the lessons the run produced.
- **Diagrams** — `oah graph export --format mermaid|dot`
  renders the Agent Graph (GitHub renders Mermaid natively);
  `oah map show --mermaid` draws the plan map; agents can save
  their own diagrams with the `diagram` tool, and each bundle's
  Markdown embeds the run graph as a Mermaid block.
- **Stats** — `oah stats [--days N]` rolls up the outcomes
  ledger and traces: runs per model with strong-success rates,
  tokens, and cost with unknown-cost runs counted honestly
  apart.

Details: [docs/ARTIFACTS.md](docs/ARTIFACTS.md).

## Documentation

| Doc | What it covers |
|---|---|
| [docs/ORCHESTRATOR.md](docs/ORCHESTRATOR.md) | Orchestrate, swarm, teams, routing (incl. outcome-fed routing), MCP, browser access |
| [docs/AUTONOMOUS.md](docs/AUTONOMOUS.md) | `oah auto`: completion-driven runs — task graphs, parallel workers, retries/replans, verification, caps, human stops, resume |
| [docs/DISCOVERY.md](docs/DISCOVERY.md) | `oah discover`, imports and their safety rules, the lessons lifecycle |
| [docs/SKILLS-AND-WORKFLOW.md](docs/SKILLS-AND-WORKFLOW.md) | The built-in skills and the workflow adaptations behind them |
| [docs/UI.md](docs/UI.md) | The CLI design language and the plain-when-piped contract |
| [docs/ARTIFACTS.md](docs/ARTIFACTS.md) | Run artifact bundles, Mermaid/dot graph export, the diagram tool, `oah stats` |
| [docs/CODE-INDEX.md](docs/CODE-INDEX.md) | The built-in tree-sitter code index: extraction, resolution, ranking, the code tools and `oah code` CLI, honest limits |
| [docs/HUMAN-WAITS.md](docs/HUMAN-WAITS.md) | Human waits: detection of interactive-auth blocks, the chat panel, the `waiting_human` run status, resume, safety rules, honest limits |
| [docs/LEAN.md](docs/LEAN.md) | Lean runs: the lean prompt profile, bash-only mode, the self-kept session scratchpad, and model-managed context |
| [docs/AUTH.md](docs/AUTH.md) | Provider auth: API keys, OAuth flows, AWS chain, ADC |
| [docs/FREE-PROVIDERS.md](docs/FREE-PROVIDERS.md) | Free-tier providers ranked: allowances, card?, privacy/training warnings, setup |
| [docs/GAPS.md](docs/GAPS.md) | The field's missing safety practices, mapped to the features that close them |
| [docs/GUARDRAILS.md](docs/GUARDRAILS.md) | The never-strip list: the boundary controls a prompt/scaffolding simplification pass must not remove, and what it may |
| [docs/LANDSCAPE.md](docs/LANDSCAPE.md) | The survey of harnesses and factories behind the design |
| [docs/live-verification-2026-12-03.md](docs/live-verification-2026-12-03.md) | The 24-item live feature-verification matrix, including the bugs it found |
| [docs/code-smells.md](docs/code-smells.md) | The smell baseline the Standards review axis judges against |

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

**With Docker:**

```bash
docker build -t oah .
docker run --rm -it -v "$PWD:/work" -w /work \
  -e ANTHROPIC_API_KEY oah run "fix the failing test"
```

State (sessions, traces, artifacts, the Agent Graph) lives in
`/home/oah/.local/share/oah` in the container — mount a volume
there to keep it. Package-manager drafts (Homebrew formula,
winget manifests) live in [packaging/](packaging/README.md).

**Supported platforms:** every release ships prebuilt binaries for
**Linux x86_64, macOS (Apple Silicon and Intel), and Windows x86_64**,
built by the project's release workflow on each version tag and
verified against the release's `SHA256SUMS` at install time.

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

# Or hand the task over entirely: plan, parallel subagents,
# retries and replans, verified completion — until done, blocked
# on a human, or capped (also: oah run --until-done "<task>")
oah auto "Refactor the auth module and make the tests pass"
oah auto --resume <session file>   # pick a paused run up again

# Watch a PR and fix its CI locally (never pushes — see the Loop bullet)
oah loop --watch-pr

# Interactive chat with a resumable JSONL session
oah chat

# Browse past sessions (newest first, numbered) and pick one up again
oah sessions
oah sessions resume 1         # or equivalently: oah chat --resume 1
oah sessions handoff 1        # brief built from the transcript, not agent notes

# Plan first (read-only — ends with a plan, changes nothing),
# then rewind a session's file edits if a run went wrong
oah run --plan "Add a --json flag to oah models"
oah rewind --list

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
oah memory search "auth" --kind decision
oah memory list --kind constraint
oah memory consolidate             # advisory: hot/cold tiers, inbox, duplicates, stale episodic
oah memory consolidate --json --stale-days 30
oah graph file src/verify.rs
oah graph check                   # the paper's three invariants

# MCP: serve the built-in tools, or connect a server from oah.toml
oah mcp serve

# Skills: list the skills this project can load (SKILL.md discovery)
oah skills list

# Audit agent context files (CLAUDE.md / AGENTS.md / …) for bloat
# and leakage — advisory, edits nothing
oah audit-files

# Pin those instruction files by SHA-256 and verify them offline
# (verify is a gate: missing/differing exits non-zero, for CI)
oah audit-files --write-lock    # writes .oah/agent-files.lock — commit it
oah audit-files --verify-lock   # ok / missing / differing / unverified
```

No API key handy? Run the scripted end-to-end demo — it drives the real
loop (tool use, then a token budget stops the run) against a fake
provider and exports a trace:

```bash
bash scripts/demo.sh
```

## Providers and auth

One provider trait, five wire formats, twenty-one catalogue entries:

| Provider | Wire format | Auth |
|---|---|---|
| Anthropic | Messages API | API key · **OAuth (Claude subscription)** |
| OpenAI (`openai`, `openai-responses`) | Chat Completions · Responses | API key |
| OpenAI Codex (`openai-codex`) | Responses (Codex backend) | **OAuth (ChatGPT subscription)** |
| Google Gemini | generateContent | API key · **ADC** · OAuth (own client) |
| AWS Bedrock | Converse API | **AWS credential chain + SigV4** · Bedrock API key |
| Azure OpenAI | Chat Completions | API key · **Entra ID** (client creds / `az` CLI / managed identity) |
| Mistral, xAI, DeepSeek, Groq, Cerebras, SambaNova, NVIDIA NIM, Together, Fireworks, OpenRouter, Perplexity | Chat Completions | API key |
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
  signature N times stops the run). A degenerate-output breaker
  covers the success-shaped loop too: the same tool call (same name,
  same input) returning identical output N times in a row, success
  or failure, stops the run as a circuit breaker instead of burning
  turns to the step cap (`max_same_output` in `oah.toml`, default 3;
  0 disables it). A different call, or the same call returning
  changed output — polling a value that is actually moving — resets
  the count; different inputs returning the same output never
  accumulate. The `degenerate_output_breaker` event and the stop
  reason carry counts, the tool name, and a signature hash prefix
  only, never input or output content.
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
  Servers configured for Claude Code, Cursor, Codex, or a project
  `.mcp.json` are also picked up automatically at startup
  (`[mcp] auto_discover = false` opts out; see
  [docs/DISCOVERY.md](docs/DISCOVERY.md)).
  Discovery fails closed; a broken server warns and is skipped.
  Tool definitions are untrusted instruction text, so invisible
  Unicode (zero-width characters, bidirectional controls, tag
  characters) is stripped from descriptions and input schemas at
  discovery, with the stripped count logged; a tool name carrying
  invisible characters fails discovery outright.
  No OAuth flow for MCP yet. `oah mcp serve` exposes the built-in
  tools over stdio. A browser is just another server — see
  "Browser access via Playwright MCP" in
  [docs/ORCHESTRATOR.md](docs/ORCHESTRATOR.md).
- **Skills** — a general `SKILL.md` system: skills are directories
  with a `SKILL.md` (frontmatter `name` + `description`, body =
  instructions), discovered from `./.oah/skills/`, `./skills/`,
  `~/.config/oah/skills/`, and the skill roots other tools use
  (`./.claude/skills/`, `./.agents/skills/`, `~/.claude/skills/`,
  `~/.agents/skills/`) — the eight built-in skills (including
  `release-check`, `coding-discipline`, `diagnosing-bugs`, and
  `tdd`) are discovered by the same mechanism. Skills may declare
  `disable-model-invocation: true` to stay out of the prompt listing
  until named; `oah skills lint` checks skill documents. The
  system prompt carries only names + one-line descriptions; the
  `skill` tool loads a body on demand through the same gate and
  budgets, and each load is a trace span. `[skills]` in `oah.toml`
  can disable the system or allowlist names. A malformed `SKILL.md`
  warns and is skipped, never fails a run. `oah skills list` shows
  what was discovered and where from.
- **Agent-file audit** — `oah audit-files [--cwd <dir>]` gives the
  always-loaded context files (`CLAUDE.md`, `AGENTS.md`,
  `.claude/CLAUDE.md`, `.cursorrules`, `GEMINI.md`) a periodic
  check-up: bloat past a lean ~200-line budget (with the
  approximate token cost), formatting/lint rules and generic
  advice leaked into prose, duplicated lines within and across
  files, and long inlined procedures that belong in a skill.
  Every finding names where the content should live instead —
  linter config, skill, test/hook/permission, or the archive.
  Deterministic, no model calls, advisory: exit 0, nothing edited.
  The same command can pin the files by content:
  `oah audit-files --write-lock` records a SHA-256 of each
  discovered file in `.oah/agent-files.lock` (commit it), and
  `oah audit-files --verify-lock` recomputes the hashes fully
  offline and reports ok / missing / differing / unverified
  (present but never locked) per file. Verify is a gate, not
  advice: a missing or differing locked file exits non-zero,
  so CI catches instruction bytes that changed without the
  lock being regenerated in the same reviewed change. A hash
  proves the bytes match what was locked — not that the
  locked text is safe.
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
- **Outcome-fed routing** — every finished run records an outcome
  (checks, critic verdict, eval result, provider-error switches)
  against the model and task class that ran it. Once a model has at
  least three strong outcomes on a class, the router reorders
  equally-fitting candidates by proven success rate, and demotes
  models that repeatedly force provider-error switches. An unproven
  model stands at a neutral rate; outcomes never override a pin,
  never lift an unknown-fit model above a known-fit one, and with
  an empty ledger the decisions are identical to the static router.
  `oah models` shows each model's track record.
- **Lifecycle hooks** — the loop emits thirteen events (`run_started`,
  `run_finished`, `pre_tool`, `post_tool`, `pre_compaction`,
  `budget_warning`, `budget_stopped`, `eval_finished`,
  `model_switched`, `skill_loaded`, `human_wait`,
  `tool_calls_refused`, `degenerate_output_breaker`), each recorded
  as a trace span so evals can grade them. `[[hooks]]` entries in `oah.toml` run a
  shell command per event with the event JSON on stdin; stdout is
  captured into the span. Every payload names the running model
  (`provider`, `model`, `canonical_model`, `context_window_size`
  — null when no honest window is catalogued), so a hook policy
  can act on the model and its context, not just the tool. A
  failing or slow hook warns and never crashes the run — except
  a `pre_tool` hook exiting with code 2, which denies that tool
  call (the model sees the denial, the run continues). An
  identical hook warning is shown once per run; repeats are
  counted and the count is reported with the run's warnings,
  never silently dropped. Hooks can
  only deny, never approve: they exist only in your own config,
  never in a skill or agent definition the model can write.
- **Auto-evals** — `oah run --eval` grades the run's own trace with
  `oae replay` and exits 2 when the eval fails. When OpenAgentEval is
  not installed the verdict is an honest skip, never a fake grade.
- **Memory + knowledge graph** — typed long-term memory (episodic,
  fact, decision, constraint, intention, procedure) with token-overlap
  recall before planning (failures rank first) and a JSONL knowledge
  graph in the Agent Graph paper's schema. Active constraints and
  intentions coming due are standing context in every run, whether
  or not they match the task; secret-shaped text is redacted at
  write time, and tool output is secret-redacted before the
  model, the session file, traces, events, and the tool-output
  index see it (key names stay visible, values do not). Every
  run records its trace and appends a memory;
  `oah graph check` verifies the paper's three invariants. A
  `remember` tool lets an agent store a typed fact deliberately, as a
  memory record and a graph node. Local files only — no cloud memory
  service, no per-hour graph bill.
- **Discovery + lessons** — MCP servers and skills from other
  tools' configs (Claude, Copilot, Codex, Cursor) are picked up
  automatically at run start and recorded as graph nodes;
  `oah discover` inventories them and `--import` appends new
  servers to `oah.toml` with secret-looking values written as
  `${VAR}` name references only. The lessons loop
  captures candidate lessons deterministically from trace facts
  (check failed→fixed, critic block, gate denial, eval failure),
  promotes them only on confirming evidence from a later run, and
  gives each established lesson a disposition (become a check, a
  review standard, a documentation pointer, or a prune flag) via
  `oah learn --apply`.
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
  interactively, allowed without asking only with an explicit
  `--approve-all` — the standing-approval opt-in. Otherwise approval
  is one attempt with its exact scope shown: the tool, the action,
  the pattern that matched, the working directory, the sandbox
  (mode, network, credential visibility, writable roots — or that
  it does not apply to this tool), and the declared write scope,
  with unknowns named as unknown. Nothing is cached, so a retry of
  the identical call asks again; an action whose scope cannot be
  established (e.g. an empty subject) is denied without asking.
  A denial records why: declined at the prompt, approval input
  closed (EOF) or errored before a decision, no approval channel
  in a non-interactive run, or standing approval not covering the
  request — a broken or absent approval channel always denies,
  never approves, and is never recorded as a human saying no.
  Pattern matching normalizes separators, so a gated command
  re-issued as data through a wrapper tool is still caught — a fix
  made after live testing proved the wrapped form could evade the
  original matcher.
  Reads are a boundary too: a `read`/`grep` target outside the
  working directory (including `..` traversal and a symlink
  pointing out) needs a fresh one-attempt approval — asked
  interactively, denied non-interactively — and `--approve-all`
  never covers it, so standing approval for the human-only list
  is not a blanket licence to read anywhere on disk.
  Inside-workspace reads are unchanged and never prompt.
  Deletions are a boundary of the same kind: a shell deletion
  whose target is not literally visible in the command — a glob
  (`rm -rf *`), a variable or command substitution
  (`rm -rf "$DIR"`), targets selected by a search
  (`find . -name '*.tmp' -delete`) or supplied on stdin
  (`ls | xargs rm`), or a relative target after a directory
  change (`cd build && rm -rf out`) — needs a fresh one-attempt
  approval even under `--approve-all`, and is denied when nobody
  can be asked, because standing approval was given without
  seeing what would actually be deleted. A deletion naming its
  exact literal target (`rm -rf build`) keeps its existing
  behaviour.
  Agent instruction files are a boundary of the same kind:
  writing or editing `CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, or
  `.cursorrules` — at any depth, so `pkg/CLAUDE.md` and
  `.claude/CLAUDE.md` count, and through a symlink that
  resolves to one — changes the rules future agents in that
  tree work under, so it needs a fresh one-attempt approval
  even under `--approve-all`, and is denied when nobody can
  be asked. Shell commands that clearly write to one (an
  output redirection onto it, `tee` naming it, `sed -i`
  editing it, a `cp`/`mv` destination) are the same boundary.
  Reading one is unchanged: `cat`/`grep` of `CLAUDE.md`,
  copying away from it, and ordinary file writes never
  prompt.
- **Prompt caching** — on the Anthropic API the harness now
  *requests* the caching it already measured: `cache_control`
  breakpoints on the system prompt, the tool schemas, and a
  rolling breakpoint on the conversation, so the resent prefix is
  billed at the cache-read rate (cache usage was already parsed
  and priced; automatic-caching providers needed no change).
  `prompt_cache = false` in `oah.toml` restores the old wire
  shape exactly.
- **Checkpoints & rewind** — before each run / chat turn a
  checkpoint opens; the tool layer snapshots a file's pre-edit
  bytes the first time `write`/`edit` touches it (bounded per
  file, per checkpoint, and per store). `oah rewind` restores a
  session's files; chat `/rewind` restores files *and* truncates
  the conversation, recorded in the session so a resume replays
  the truncated history. A restore refuses any checkpoint whose
  recorded paths escape its root. Shell-command changes are not
  tracked — git remains the undo for those, and every rewind
  says so.
- **OS sandbox for shell commands** — `[sandbox] mode =
  "workspace"` (or `--sandbox workspace`) wraps `bash` in
  bubblewrap (Linux) or a Seatbelt profile (macOS): the
  filesystem is read-only except the workspace, `/tmp`, and
  configured extra roots, and the network is off unless enabled.
  Saved credential locations under `$HOME` (`.ssh`, `.aws`,
  `.gnupg`, `.azure`, `.kube`, `.docker`, `.config/gh`,
  `.config/gcloud`, `.netrc`, `.git-credentials`) are hidden
  from sandboxed commands by default, so a command that only
  needs the workspace cannot read your saved logins; set
  `[sandbox] credentials = "visible"` to opt out. A credential
  location that contains the workspace itself is left alone —
  you pointed the sandbox there on purpose.
  It composes with the gate rather than replacing it — gated
  commands are still gated first — and it fails closed: a
  requested sandbox with no backend refuses the command instead
  of running it bare.
- **Tool output that keeps its ending** — a result over the
  character budget is truncated from the middle: head and tail
  survive (the error or summary at the end is usually the point),
  one marker names how much was omitted and says plainly that the
  middle is not saved anywhere. Shell commands and hooks run
  non-interactively — stdin closed, `TERM=dumb`, `NO_COLOR=1`,
  and no credential prompt, editor, or pager opening on a pipe
  nobody can answer (`GIT_TERMINAL_PROMPT=0`, `GIT_EDITOR=false`,
  `PAGER=cat`, yielding to values you already set; a per-call
  `env` on the `bash` tool overrides).
- **Bounded file intake** — `read` and `grep` treat file
  contents as hostile until bounded: each file is scanned
  linearly in fixed chunks under an 8 MiB budget, only the
  first 4 KiB of any line is kept (the rest is counted and
  discarded as it streams past), and `grep` also caps the
  whole search (10,000 files / 64 MiB). A single huge line
  with no newline cannot make the harness allocate or scan
  without limit. Every truncation and budget stop is marked
  in the result — a capped scan says coverage was incomplete
  instead of reporting a clean "no matches" or end of file
  it never reached.
- **Bounded pattern matching** — glob patterns are
  model-supplied input at a boundary, so they are treated like
  one: at most 1,024 bytes (paths matched against them at most
  4,096), matched iteratively in pattern × path time. A crafted
  pattern with many stars (`*a*a*a*…b` against a long run of
  `a`s) cannot hang the harness or exhaust its stack, an
  over-limit pattern is refused by name with its size — never
  echoed, never silently matching nothing — and an over-limit
  write-scope entry matches nothing, failing closed. What
  matches is unchanged: `*` stays inside one path segment,
  `**` crosses `/`, and `**/` collapses.
- **Write-scope enforcement** — declared ownership is now a
  control, not just a report: `oah run --scope 'src/**'`
  (repeatable) or an orchestrate contract's ownership makes the
  tool layer refuse `write`/`edit` outside it, with paths
  lexically normalized so `..` traversal cannot slip past. The
  surgical partition still reports over the same patterns.
- **Plan mode** — `oah run --plan` and chat `/plan`: read-only
  tools only, enforced at three layers (definition allowlist,
  plan registry, and the loop itself, which also covers
  interactive sessions). The turn ends with a plan and changes
  nothing.
- **Spec gate** — with `require_spec`, a run refuses to start without a
  spec; a provided spec governs the run via the system prompt.
- **Cross-family critic** — an optional second-model review (advisory or
  blocking). Startup **refuses** a critic from the builder's own model
  family — including routed models (a Bedrock/OpenRouter Claude is still
  family `anthropic`) — unless explicitly overridden.
- **Context compaction with subagent caps** — deterministic extractive
  compaction (tools used, files touched, commands run) at a configurable
  context cap. The accounting counts an incoming prompt's estimated
  size before the step it arrived for, so a large prompt on a long
  conversation compacts preventively instead of overflowing first;
  the counts (never prompt content) ride in the `pre_compaction`
  event and the compaction span. Subagents spawned via the `task`
  tool get a smaller cap,
  their own step limit, and a nested trace. A compaction governor stops
  the run when compactions keep happening with no novel tool call
  between them — compaction discarding what the next step needs, the
  re-read triggering another compaction — instead of looping
  (`[compaction] max_without_progress`, default 3; 0 disables it).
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
- **Autonomous mode** — `oah auto "<task>"` (also
  `oah run --until-done "<task>"`, and `/auto <task>` in chat)
  is the completion-driven driver: a planner decomposes the
  task into a track graph (`blocked_by` edges, declared file
  ownership — enforced as worker write scope), the ready
  frontier runs as parallel delegated workers (routed per
  subtask in router mode), a failed track retries with a
  changed approach up to `[auto] max_track_attempts` (default
  3), and when every track is done the run *verifies* — a
  `--check` command, the configured `[[checks]]`, or a
  fresh-context verifier agent — and a failed verification
  replans from the gaps into the next round (default cap 8).
  Stops are the honest three: `completed` (verification
  passed — the only success), `waiting_human` (a worker's
  step blocked on an out-of-band action, a human-only track,
  a gate denial, or a track that exhausted its attempts —
  independent branches always finish first, and
  `oah auto --resume <session>` answers the ask and keeps
  driving), or a cap stop naming the cap (rounds, the run's
  token/cost budget, or the wall clock) with the task NOT
  complete. Run state persists beside the session
  (`<session>.auto.json`) after every transition, and the
  caps are printed before any model spend so the leash is
  known up front.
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
  `--resume <file>`. `oah sessions` lists them newest first,
  numbered from 1 (date, message count, first message, file
  name; a corrupt file is listed with an unknown count, never
  dropped), and `oah sessions resume <n>` — or
  `oah chat --resume <n>` — continues one by number. An
  existing path always wins over a number, and chat names its
  session's number at start so the two connect. If a session
  ended mid-turn — the last recorded tool call has no recorded
  result, or the file's last line is truncated — resume warns
  that the action may have already run before the crash,
  records an `interrupted_turn` event, and tells the model the
  outcome is unknown so it verifies the current state before
  repeating any side-effecting action instead of silently
  re-running it. Session files
  also record each request's usage (cached tokens included)
  and every failed request as a typed error (`quota`,
  `rate_limit`, `auth`, `context_length`, `network`,
  `provider`, `tool`, `unknown`) — `oah sessions` shows the
  per-type error summary when a session has any, so a run
  that died on quota never reads as a neutral completion. A
  session still waiting on a human decision (a recorded
  human wait with no resolution) is marked in the list with
  its pending count and kind — `1 pending (human_wait:bash)`,
  never the blocked command — until the decision is
  answered, so a paused run is never buried as merely old.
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
max_same_output = 3   # degenerate-output breaker; 0 disables it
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

[sandbox]
mode = "workspace"   # shell commands: workspace writable, rest read-only
network = false      # no network inside the sandbox unless enabled
# writable = ["/extra/root"]
# credentials = "hidden"  # default; "visible" lets sandboxed commands
                          # read saved logins under $HOME (.ssh, .aws, ...)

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

- **Live verification is partial, and labelled.** The core paths were
  exercised end to end against a real model in the 24-item live
  campaign of 2026-12-03 (MCP servers, routing and fallback, swarm,
  teams, compaction, resume, gates, hooks, verify, evals — all
  passing, with four real bugs found and fixed along the way; see
  [docs/live-verification-2026-12-03.md](docs/live-verification-2026-12-03.md)).
  Provider adapters are additionally verified against local mock
  HTTP servers (wire formats, streaming parsers, SigV4 against AWS's
  documented test vector, OAuth refresh, ADC exchange). Some paths
  remain mock-only — notably the Bedrock and Azure wire formats and
  chat over an OAuth subscription on a corporate SSO machine — and
  the docs say so where it applies.
- **The sandbox is opt-in and covers shell commands only.**
  With `[sandbox] mode = "workspace"`, `bash` commands run under
  bubblewrap/Seatbelt (workspace writable, the rest read-only,
  network off by default). The harness's own file tools, MCP
  servers, and hooks run outside it — hooks are your own shell
  commands and run with your permissions; the harness only bounds
  them (timeout, output cap, `pre_tool` deny). There is no
  Windows sandbox backend yet (workspace mode fails closed
  there). For genuinely untrusted tasks, a container or VM is
  still the right boundary.
- **Model switching is failure-triggered only.** It switches on
  provider errors or a critic rejection — it does not move a run
  mid-flight by cost, and subagents do not inherit a mid-run
  switch. Up-front selection is the separate, opt-in router: a
  keyword heuristic over the task text with curated tiers for
  catalogue models only and static catalogue prices; outcome-fed
  routing adjusts picks by measured track record, but it does not
  learn prices (see docs/ORCHESTRATOR.md).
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
- **CI runs per push** (Ubuntu + macOS: build, test, clippy) and
  the release workflow builds the four platform binaries on
  version tags. `cargo test` is the gate — 623 tests pass.

## Development

```bash
cargo test            # 635 tests: loop, tools, gate, verify, providers (mock), auth, SigV4, orchestrator, economics, MCP, memory/graph, evals, skills, discovery, lessons, routing + outcome-fed routing, hooks, UI, prompt caching, checkpoints/rewind, sandbox, write scope, plan mode
cargo run --example demo
```

Contributions welcome — see [CONTRIBUTING.md](CONTRIBUTING.md). The
design research behind this project lives in
[docs/LANDSCAPE.md](docs/LANDSCAPE.md) and [docs/research/](docs/research/).

## License

MIT — see [LICENSE](LICENSE).
