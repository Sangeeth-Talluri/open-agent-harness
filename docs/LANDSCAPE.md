# Landscape: the open-source agent-harness field, reviewed

*Surveyed 2026-11-30 / 2026-12-01 (UTC). Stars, license, and last-push
dates are exact values from the GitHub API (`gh api repos/<owner>/<repo>`);
every project's README (and, for pi, key source files) was read in full.
Star counts move daily. Full research notes: [docs/research/](research/).*

An **agent harness** is everything around the model that turns it into a
worker: the loop, the tools, the session store, the context manager, the
provider/auth layer, and — the part this project cares about — the
*engineering controls* that keep an unattended agent honest and bounded.

## The field

| Project | Stars | License | Language | What it is |
|---|---:|---|---|---|
| [OpenCode](https://github.com/anomalyco/opencode) (ex-`sst/opencode`) | 230,263 | MIT | TypeScript | Provider-agnostic coding agent (TUI/desktop, client-server) |
| [Codex CLI](https://github.com/openai/codex) | 136,909 | Apache-2.0 | **Rust** | OpenAI's local terminal coding agent |
| [pi](https://github.com/earendil-works/pi) (ex-`badlogic/pi-mono`) | 124,932 | MIT | TypeScript | Mario Zechner's minimal agent toolkit: unified LLM API + loop + coding-agent CLI |
| [Gemini CLI](https://github.com/google-gemini/gemini-cli) | 109,451 | Apache-2.0 | TypeScript | Google's terminal agent (now enterprise Code Assist only; free users moved to Antigravity CLI) |
| [OpenHands](https://github.com/OpenHands/OpenHands) | 94,643 | MIT | TypeScript* | "Agent Canvas" control plane hosting its own + third-party agents over ACP |
| [Cline](https://github.com/cline/cline) | 72,015 | Apache-2.0 | TypeScript | Autonomous coding agent: SDK + IDE extension + CLI |
| [goose](https://github.com/aaif-goose/goose) (ex-`block/goose`) | 57,179 | Apache-2.0 | **Rust** | General-purpose local agent on the reusable oi-kit runtime; MCP-native |
| [Aider](https://github.com/Aider-AI/aider) | 50,327 | Apache-2.0 | Python | Terminal pair programming; repo map instead of a growing transcript |
| [oh-my-pi](https://github.com/can1357/oh-my-pi) | 40,232 | MIT | TypeScript + Rust | "Batteries included" pi fork: 31 tools, LSP/DAP, subagents, ~80k lines of Rust core |
| [Kilo Code](https://github.com/Kilo-Org/kilocode) | 28,171 | MIT | TypeScript | Agentic engineering platform; its CLI is an OpenCode fork |
| [Roo Code](https://github.com/RooCodeInc/Roo-Code) | 24,234 | Apache-2.0 | TypeScript | **Archived — shut down 2026-05-15** |
| [SWE-agent](https://github.com/SWE-agent/SWE-agent) | 20,897 | MIT | Python | Research agent for GitHub issues (SWE-bench); README now recommends mini-swe-agent |
| [Rig](https://github.com/0xPlaygrounds/rig) | 9,332 | MIT | **Rust** | LLM application library (20+ providers) that also ships a coding agent |

\* OpenHands' repo is now the TypeScript control plane; its agent SDK is a
separate Python repo.

**Amp** is listed in many comparisons but is **not open source** — there is
no public repository; it is a proprietary product (spun out of Sourcegraph).
It is excluded from the matrix rather than listed on reputation.

Closed/commercial reference points: **Claude Code** (Anthropic),
**Microsoft Copilot Cowork** (the harness-engineering benchmark — see
below), Devin, Factory.ai.

## pi and oh-my-pi, closely

Pi is the design reference for minimal harnesses, and its layering is the
lesson: a provider layer (`pi-ai`) that knows nothing about agents, an
agent runtime (`pi-agent-core`) that knows nothing about terminals, and a
CLI layer that owns product policy. Each is usable standalone. Its other
borrow-worthy ideas:

- **One canonical message model, one bridge.** Internal messages are
  extensible; only `user | assistant | toolResult` may reach a model, via
  an explicit conversion step.
- **JSONL sessions as a tree**, so a session can branch and be replayed;
  the transcript itself carries the system prompt and the tool loadout,
  so replay reconstructs both.
- **A deliberately tiny tool set** (read/write/edit/bash at the core) with
  hard output bounds (2,000 lines / 50 KB per result, spill-to-file).
- **Streaming everywhere**, with fine-grained events for text, thinking,
  and tool execution.
- **Supply-chain discipline**: exact-pinned deps, minimum release age,
  installs with scripts disabled.

Oh-my-pi shows what users bolt on when the minimal core meets real work:
31 built-in tools, LSP and a real DAP debugger wired into editing,
**hashline edits** (lines anchored by content hash; stale anchors are
rejected before writing — it attacks exact-match edit's failure loop),
first-class subagents in isolated worktrees returning schema-validated
results, an **advisor model** that reads every turn and can inject
concerns, and cross-session memory. Its existence is evidence about which
gaps in the minimal design hurt most.

But the study also found what *neither* fixes (full detail in
[research/pi-and-oh-my-pi.md](research/pi-and-oh-my-pi.md)):

- **No verification loop.** Nothing checks the work is correct; the loop
  ends when the model decides it ends. The advisor is advisory.
- **No revert test, no undo discipline** for edits.
- **No human-only boundary.** Pi has *no* permission system at all, by
  design; pushes, publishes, and purchases are just bash calls.
- **No budgets or circuit breakers.** No max turns, cost, or wall-clock in
  the core loop (`while (true)`); usage is displayed, never enforced.

## What the survey found across all harnesses

- **OAuth/subscription login is rare.** Only Codex CLI (Sign in with
  ChatGPT) and Gemini CLI (Sign in with Google) make it the primary path.
  OpenCode is the only open harness treating OAuth, API keys, and ambient
  cloud credentials as equal first-class methods — Bedrock via the native
  AWS credential chain, Azure via Entra ID, Vertex via ADC. Explicit
  Bedrock support: goose, Cline, Rig, OpenCode. Gemini CLI is Google-only.
- **Hard cost budgets are a research-harness feature, not a product
  feature.** SWE-agent/mini-swe-agent are the only ones with documented
  explicit limits (per-instance cost limit, default $3.00; call and step
  limits). No daily-driver tool documents a dollar budget knob — runaway
  protection rests on approvals or provider-side limits.
- **Compaction has converged** on LLM summarisation with a pinned head
  and an intact recent tail (OpenHands' condenser pipeline, Codex,
  OpenCode, goose). Aider is the outlier: a repo map instead of a growing
  transcript, and no subagents.
- **The centre of gravity moved from "agent" to "platform."** OpenHands
  is now a control plane hosting other agents; goose ships its runtime as
  a composable library; Cline ships an SDK, multi-agent teams, and
  cron-scheduled agents; Kilo's CLI is an OpenCode fork. The loop itself
  is commoditising — persistence, auth, provider breadth, and
  orchestration are the differentiators.

## The harness-engineering literature

Four bodies of writing now define the discipline (full synthesis in
[research/harness-engineering.md](research/harness-engineering.md)):

- **OpenAI, "Harness engineering: leveraging Codex in an agent-first
  world"** — the repository as the system of record; progressive
  disclosure (`AGENTS.md` as a map, not a monolith); invariants enforced
  mechanically; entropy/garbage-collection agents fighting drift.
- **Birgitta Böckeler (martinfowler.com), "Harness engineering for
  coding agent users"** — guides (feedforward) + sensors (feedback) as
  one system; computational controls first; the steering loop: every
  repeated failure becomes a harness improvement.
- **Microsoft, "Lessons from building Copilot Cowork"** — the factory
  benchmark: spec gate, honest checks ("every check reports how many
  files it checked"; every check ships with a fail-on-purpose test),
  the revert test, a cross-family critic, pre-declared loop limits
  ("stops after 20 rounds or after hitting the same CI failure three
  times"), durable state, and a human-only boundary for deploys and
  configuration.
- **Anthropic's agent posts** — "Building effective agents" (workflows
  vs agents; evaluator-optimizer), the multi-agent research system write
  -up (orchestrator-workers; scale effort to task; end-state evaluation),
  and the long-running-agent harness posts (structured handoffs between
  context windows; independent, sceptical evaluators; "done" negotiated
  in advance as sprint contracts).

## The gap matrix, extended to harnesses

OpenSoftwareFactory's survey scored 18 open-source *factory* projects on
the Cowork practices. This table extends the same scoring to the
*harnesses* above (from their READMEs/docs as read for this survey;
"not documented" is itself the finding — an undocumented safety practice
cannot be relied on). Y = yes · P = partial · N = no / not documented.

| Practice | OSS factories (18) | Harness field (this survey) | OpenAgentHarness |
|---|---:|---:|---|
| Revert test | **0 Y** / 2 P / 16 N | 0 of 13 | **Y** |
| Honest checks (checked-counts + fail-on-purpose) | **0 Y** (1 strong P) / 7 P / 10 N | 0 of 13 | **Y** |
| Human-only boundary (enforced) | 1 Y / 4 P / 13 N | ~0 (approvals exist; a never-do list does not) | **Y** |
| Cross-family critic as an invariant | 0 (1 Y as a default, collapsible) | 0 (omp's advisor is same-config, advisory) | **Y** |
| Numeric loop limits (documented) | 2 Y / 3 P / 13 N | 1 of 13 (SWE-agent) | **Y** |
| Dollar/token budgets enforced | rare | 1 of 13 (SWE-agent) | **Y** |
| Spec gate | 2 Y / 8 P / 8 N | rare | **Y** |
| OAuth + API key + ambient cloud auth | — | 1 of 13 (OpenCode) | **Y** |
| Durable, resumable sessions | 5 Y / 10 P / 3 N | most (JSONL or DB) | **Y** |
| Trace/eval export | — | rare | **Y** (OpenAgentEval format) |

The pattern is consistent across both surveys: the practices that keep an
unattended agent honest — revert test, honest checks, a human-only
boundary, a critic that cannot quietly become the same model, and hard
numeric limits — are exactly the practices the field has not shipped.
That is the gap [docs/GAPS.md](GAPS.md) maps to this harness's features.
