# Open-Source Agent Harness Survey (excluding pi / oh-my-pi)

**Verification method:** Every repo below was checked live with `gh api repos/<owner>/<repo>`
(stars, license SPDX, primary language, `pushed_at`, archived flag) and its README was read
in full via `gh api repos/<owner>/<repo>/readme`. Deeper feature claims are marked:
**(README)** = stated in the README read for this survey; **(docs/search)** = confirmed from
official docs or a targeted web search during this survey; **(not documented)** = not found in
the README/docs checked — do not assume it exists.

**Verification date:** 2026-11-30 (US Eastern) / 2026-12-01 UTC — `pushed_at` values below are
exactly as returned by the GitHub API at survey time.

> ⚠️ Three repos have moved since the task was written:
> `block/goose` → **`aaif-goose/goose`** (now under the Linux Foundation's Agentic AI Foundation),
> `sst/opencode` → **`anomalyco/opencode`**, and `All-Hands-AI/OpenHands` → **`OpenHands/OpenHands`**.
> `0xPlaygrounds/rig-core` does **not** exist as a repo (404) — Rig is **`0xPlaygrounds/rig`**;
> `rig-core` is a crate inside it.

---

## Master table

| Project | Repo (current) | What it is (one line) | Stars | License | Language | Last push (API) | Status |
|---|---|---|---:|---|---|---|---|
| goose | aaif-goose/goose | General-purpose local agent (desktop + CLI) built on the reusable oi-kit Rust runtime, MCP-native | 57,179 | Apache-2.0 | Rust | 2026-12-01 | Active |
| Codex CLI | openai/codex | OpenAI's local terminal coding agent | 136,909 | Apache-2.0 | Rust | 2026-12-01 | Active |
| Rig | 0xPlaygrounds/rig | Rust LLM application **library** (20+ providers) that also ships a plugin-based terminal coding agent | 9,332 | MIT | Rust | 2026-12-01 | Active, pre-1.0 |
| Aider | Aider-AI/aider | Terminal AI pair-programming with repo map + automatic git commits | 50,327 | Apache-2.0 | Python | 2026-05-22 | Active but slow cadence (no push since May 2026 at survey time) |
| OpenHands | OpenHands/OpenHands | Self-hosted "Agent Canvas" control centre that runs OpenHands + third-party (ACP) agents locally/remotely/in cloud | 94,643 | MIT | TypeScript* | 2026-12-01 | Active |
| SWE-agent | SWE-agent/SWE-agent | Research agent that takes a GitHub issue and autonomously fixes it (SWE-bench) | 20,897 | MIT | Python | 2026-11-23 | Active, but team now recommends **mini-swe-agent** (README warning) |
| Cline | cline/cline | Autonomous coding agent as SDK + IDE extension + CLI + desktop app | 72,015 | Apache-2.0 | TypeScript | 2026-11-30 | Active |
| Roo Code | RooCodeInc/Roo-Code | VS Code "dev team of agents" (Cline fork) with modes | 24,234 | Apache-2.0 | TypeScript | 2026-05-15 | **ARCHIVED — extension shut down May 15 (README)** |
| Kilo Code | Kilo-Org/kilocode | All-in-one agentic engineering platform (VS Code / JetBrains / CLI / cloud); CLI is an OpenCode fork | 28,171 | MIT | TypeScript | 2026-12-01 | Active |
| Gemini CLI | google-gemini/gemini-cli | Google's terminal agent for Gemini — now enterprise Code Assist only | 109,451 | Apache-2.0 | TypeScript | 2026-12-01 | Active but **narrowed**: free/Google-AI-plan users moved to Antigravity CLI on 2026-06-18 (README) |
| OpenCode | anomalyco/opencode | The open-source coding agent (TUI/desktop, client-server, provider-agnostic) | 230,263 | MIT | TypeScript | 2026-12-01 | Active — largest star count in this set |
| Amp | — (no repo) | Frontier terminal coding agent, ex-Sourcegraph | n/a | **Proprietary / closed source** | n/a (npm CLI) | n/a | **NOT open source — see §12** |

\* OpenHands' GitHub "primary language" now reports TypeScript because this repo is the Agent Canvas
frontend/orchestration layer; the actual agent/SDK lives in `OpenHands/software-agent-sdk` (Python).

---

## Per-project detail

### 1. goose — aaif-goose/goose
- **What:** General-purpose agent for coding, research, writing, automation, data analysis; native desktop app (macOS/Linux/Windows) + CLI; also usable as a backend for your own app over ACP (`goose acp`) (README).
- **Agent loop:** The new **oi-kit** runtime in the same repo: "Compose an agent from a state machine, operations, tools, model providers, and context management… Compose operations for tool execution, approvals, compaction" (README). Your app owns interface, policies, storage.
- **Tool model:** MCP-first — "Connect tools and data through the Model Context Protocol" (README); extensions = MCP servers.
- **Session persistence:** Yes — "Resume from saved state… let the state machine determine what to do next from the persisted conversation"; saved conversations are a core goose/ACP feature (README).
- **Provider/auth:** 85+ providers incl. Anthropic, OpenAI, Gemini, OpenRouter, **Amazon Bedrock** (README); API keys per provider; can also **load local models in-process** with no Ollama/separate server (README). No subscription-OAuth login flow documented in README.
- **Compaction:** Yes — compaction is a first-class, composable oi-kit operation; Python/Kotlin bindings "currently cover model providers, streaming, and conversation compaction" (README).
- **Subagents:** Not described in the current README (not documented here).
- **Verification/eval:** Approvals are a composable operation (README); no built-in eval/benchmark harness described in README.
- **Limits/budgets:** No dollar budget or turn cap stated in README (not documented).

### 2. Codex CLI — openai/codex
- **What:** "A coding agent from OpenAI that runs locally on your computer"; also IDE extension, desktop app (`codex app`), and a separate cloud product (Codex Web) (README).
- **Agent loop:** Local terminal loop, sandboxed execution with approval modes (details in linked developer docs, not the README itself).
- **Tool model:** Built-in file/shell tools + MCP support (docs, not README).
- **Session persistence:** Yes — resumable local sessions (docs); README itself only covers install/auth.
- **Provider/auth:** **OAuth — "Sign in with ChatGPT"** for Plus/Pro/Business/Edu/Enterprise plans is the recommended path; **API key** also supported with extra setup (README). This is the clearest subscription-OAuth flow in the set alongside Gemini CLI.
- **Bedrock/Azure:** Not in README. Codex is OpenAI-first; alternative providers are a config/docs topic — treat Bedrock/Azure support as **not verified in this survey**.
- **Compaction:** Yes (docs/search) — `codex-rs/core/src/compact.rs`: prompt-turn summarisation keeping verbatim user messages + a summary; no published eval of its quality was found.
- **Subagents:** Supported in current Codex (docs-level feature; not in README — not verified here beyond that).
- **Verification/eval:** Sandbox + approval policy is its main safety/verification surface; no user-facing eval harness in README.
- **Limits/budgets:** Bounded by ChatGPT plan usage limits when on OAuth, or by API spend when on a key; no in-tool dollar budget knob documented in README.

### 3. Rig — 0xPlaygrounds/rig
- **What:** Primarily a **Rust library** for building LLM apps — "over 20 model providers and a dozen vector stores behind one interface" — covering completion, embedding, transcription, audio, image; follows OpenTelemetry GenAI conventions. It **also ships `rig`, a terminal coding agent built on the library that you extend with Bevy plugins** (README). Not a like-for-like CLI competitor; it's the build-your-own option.
- **Agent loop (library):** `AgentBuilder` → `agent.prompt(...)`; agents with tools, streaming, typed hooks (README). Coding agent: tools/commands/sessions/sign-in/TUI are **each a plugin** that can be turned off/replaced; `/reload` rebuilds the agent with your changes and keeps the session (README).
- **Tool model:** Library tool traits + derive macros; MCP via `rig-rmcp` / `rig-mcp-client` plugin (README).
- **Session persistence:** `rig-memory` crate = "saved conversations"; `rig-cassette` = record-and-replay of model traffic (README) — the closest thing here to a built-in eval/replay fixture system.
- **Provider/auth:** 20+ providers via env API keys (e.g. `OPENAI_API_KEY`); the CLI agent's `/login` lets you "sign in or save an API key" (README). Dedicated crates: **`rig-bedrock`** (AWS), `rig-vertexai`, `rig-gemini-grpc`, `rig-candle` (local models), `rig-fastembed` (README). Azure: not named in README (not documented).
- **Compaction:** A `rig-fold` plugin exists in the harness crate list (README) — folding/compaction as a replaceable plugin; details not in README.
- **Subagents:** Not a headline README feature (not documented).
- **Verification/eval:** Record/replay (`rig-cassette`) + OpenTelemetry GenAI tracing are its verification story; no benchmark suite claimed.
- **Limits/budgets:** Library-level — caller's responsibility; no built-in dollar budget in README. **Pre-1.0: "releases break APIs"** (README) — the main adoption risk.

### 4. Aider — Aider-AI/aider
- **What:** "AI pair programming in your terminal" — start a new project or work on an existing codebase (README).
- **Agent loop:** Chat-driven edit loop, deliberately human-in-the-loop rather than fully autonomous; distinctive **repo map** (a map of the whole codebase) supplies context instead of dumping files. Architect/editor-style multi-model use and lint/test feedback are core.
- **Tool model:** No general tool-calling/MCP tool model in the classic sense — the model returns structured edits; Aider applies them, **auto-commits to git with sensible messages**, and can **automatically lint and test after every change and fix what fails** (README).
- **Session persistence:** Chat history + git history are the persistence; git commits make every change diffable/undoable (README).
- **Provider/auth:** API keys only (`aider --model sonnet --api-key anthropic=<key>` etc.) (README). Via its LLM layer it connects to "almost any LLM, including local models"; best with Claude/DeepSeek/OpenAI models (README). Bedrock/Azure are reachable through that provider layer (docs-level, not README-verified here). No OAuth subscription login.
- **Compaction:** No summarisation-style compaction documented; context is managed by the repo map + explicit file add/drop instead (README features).
- **Subagents:** No (not documented; single-agent design).
- **Verification/eval:** Strongest *public* eval culture here: Aider publishes **LLM leaderboards** (its own polyglot/edit benchmarks) linked from the README; built-in lint+test loop is its per-change verification.
- **Limits/budgets:** Shows token/cost usage per session in normal use (docs-level); no hard dollar cap documented in README.
- **Health note:** `pushed_at` 2026-05-22 — by far the stalest active project in this set at survey time.

### 5. OpenHands — OpenHands/OpenHands
- **What:** Now positioned as **Agent Canvas** — "the self-hosted developer control center for coding agents and automations." It runs the OpenHands agent out of the box **or third-party agents (Claude Code, Codex, Gemini, Pi, OpenCode, any ACP agent)** across local, Docker, VM, remote and cloud backends, with scheduled/webhook automations (Slack, GitHub, Linear…) (README).
- **Agent loop:** Event-stream architecture in the separate `OpenHands/software-agent-sdk` (Python): an append-only event log is the source of truth; the default agent is the CodeAct-style agent from the SDK (docs/search).
- **Tool model:** SDK tools (bash, file editing, browsing) executed in a sandbox — per-conversation Docker containers are a first-class run mode (README).
- **Session persistence:** Yes — conversations and state persist in a named Docker volume / state dir and survive container replacement; multiple backends can be switched without losing the conversation (README).
- **Provider/auth:** "Bring your own model — use with any LLM", multiple named LLM profiles (README). API-key based (LiteLLM-style provider config in the SDK, incl. Bedrock/Azure routes — docs-level, not README-verified here). No subscription OAuth for models.
- **Compaction:** **Best-in-set.** The SDK's condenser system: default `LLMSummarizingCondenser` summarises older events while pinning the first events and keeping recent ones intact; condensers are composable/pipeline-able, and historically OpenHands shipped ~10 strategies (observation masking, recent-events, amortized forgetting, structured summary, LLM-attention…) (docs/search).
- **Subagents:** Yes — multi-agent/delegation and automations that decompose issues into tasks are core to the platform pitch (README/docs).
- **Verification/eval:** Born from the SWE-bench research ecosystem; security analysis of agent actions is a documented SDK concern (docs/search). No single user-facing "eval score" feature in the Canvas README.
- **Limits/budgets:** SDK-level iteration/budget controls exist (docs-level); no dollar budget stated in README.
- **Caution:** Repo boundaries have moved — the agent itself is **not** in this repo any more; evaluating "OpenHands" means evaluating Canvas (TS) + software-agent-sdk (Python) + automation together (README architecture table).

### 6. SWE-agent — SWE-agent/SWE-agent
- **What:** Research harness (Princeton/Stanford, NeurIPS 2024): "enables your language model of choice to autonomously use tools to fix issues in real GitHub repositories", also usable for offensive-security CTF work (EnIGMA mode) and custom tasks (README).
- **Agent loop:** Free-flowing single-agent loop through an Agent-Computer Interface (ACI) — purpose-built shell/file/viewer commands designed for LMs; "leaves maximal agency to the LM"; everything governed by **a single YAML config** (README).
- **Tool model:** ACI command set executed in a containerised environment; not MCP.
- **Session persistence:** Trajectory files per run (research-grade logging/replay), not interactive resumable sessions — it's a batch/benchmark runner, not a daily-driver CLI.
- **Provider/auth:** API keys via LiteLLM-style model config — "your LM of choice (e.g. GPT-4o or Claude Sonnet 4)" (README); Bedrock/Azure available through that layer (docs-level). No OAuth.
- **Compaction:** Context windowing / history processing is part of the ACI design (docs-level); no user-facing `/compact`.
- **Subagents:** No in the core design; a reviewer/retry layer exists for benchmark runs (docs/search).
- **Verification/eval:** **This is an eval harness by birth** — state-of-the-art claims are SWE-bench results; batch mode for benchmarking is a headline doc link (README).
- **Limits/budgets:** **Best-in-set explicit budgets** (docs/search): `per_instance_cost_limit` (default **$3.00**), `total_cost_limit`, `per_instance_call_limit` — exceeding a limit terminates the instance; mini-swe-agent exposes the same as `step_limit` (0 = unlimited) + `cost_limit` ($3.00) and raises `LimitsExceeded`.
- **Health note:** README carries a warning banner: most development has moved to **mini-swe-agent**, which "has superseded SWE-agent" and is the team's general recommendation.

### 7. Cline — cline/cline
- **What:** "The open source coding agent in your IDE, terminal, & desktop" — one engine shipped as **SDK (`@cline/sdk`), CLI, VS Code extension, JetBrains plugin, desktop app** (README).
- **Agent loop:** **Plan / Act** two-mode loop: Plan explores and asks questions; Act executes, with **every file edit and terminal command requiring approval** unless auto-approve is toggled on (README). Headless mode for CI/CD with JSON output.
- **Tool model:** Built-in file/bash/browser tools + **MCP servers** + an SDK plugin system (register custom tools and lifecycle hooks for logging/auditing/policy) (README).
- **Session persistence:** Yes — **checkpoints** track all changes so work can be undone; multi-agent team state "persists across sessions"; scheduled agents persist across restarts (README).
- **Provider/auth:** BYOK API keys / gateway keys. Provider table (README): Anthropic, OpenAI, Google, OpenRouter (200+ models), Vercel AI Gateway, **AWS Bedrock**, **Azure / GCP Vertex**, Cerebras/Groq, Ollama/LM Studio, any OpenAI-compatible API. No subscription-OAuth flow advertised in README.
- **Compaction:** Context management/truncation is handled inside the task loop (docs-level); the README's persistence story is checkpoints rather than summarisation.
- **Subagents:** **Yes — explicit "Multi-Agent Teams"**: a coordinator agent decomposes work and delegates to specialist agents, each with its own tools and context (`cline --team-name …`) (README). Also scheduled (cron) agents and messaging-platform front-ends (Slack/Telegram/Discord/WhatsApp…) (README).
- **Verification/eval:** Human-in-the-loop approvals + diff review + checkpoints are the verification model; linter/compiler errors are monitored and fixed during the run (README). No benchmark harness.
- **Limits/budgets:** Per-task cost/token display is a long-standing Cline feature (docs-level); no hard dollar cap documented in README.

### 8. Roo Code — RooCodeInc/Roo-Code  ⚠️ ARCHIVED / SHUT DOWN
- **What:** VS Code extension giving "a whole dev team of AI agents in your code editor" — a Cline fork (README).
- **Status (verified):** GitHub API reports **`archived: true`**, last push 2026-05-15. README disclaimer: **"The Roo Code Extension was shut down on May 15th"** and points users to ZooCode (community fork) and Cline.
- **Agent loop / tools:** Mode-based loop — **Code, Architect, Ask, Debug, and Custom Modes** — with MCP servers (README). Modes (per-mode model/tool/persona switching) were its differentiator vs. Cline.
- **Provider/auth:** Historically the widest provider list of the VS Code forks, incl. Bedrock/Azure/OpenRouter and a Roo provider account (historical — do not rely on it; project is dead).
- **Compaction / subagents / limits:** Historically had context condensing and "Boomerang" sub-task orchestration (historical, not re-verified — repo is frozen).
- **Verdict:** **Do not adopt.** Include in comparisons only as history; its user base migrated to Cline / Kilo Code / ZooCode.

### 9. Kilo Code — Kilo-Org/kilocode
- **What:** "The open source coding agent for building with AI in VS Code, JetBrains, or the CLI" plus a cloud agent and AI PR code reviews; **Kilo CLI is a fork of OpenCode** (README FAQ).
- **Agent loop:** Specialised switchable agents — **Code** (default), **Plan**, **Ask**, **Debug**, plus custom agents (README). "Self-checking so the agent reviews and corrects its own work" (README).
- **Tool model:** File/terminal/browser control + a **Kilo Marketplace** to install agents, skills, MCP servers and plugins (README).
- **Session persistence:** Via the OpenCode-derived CLI/session model + Kilo cloud account (README-level; details in Kilo docs).
- **Provider/auth:** **Account-based, no key needed to start**: "Create an account and you'll have access to 500+ models… at provider pricing, zero markup. No API keys required to start" (README). Also BYOK in docs. Mid-task model switching across 500+ models (README).
- **Bedrock/Azure:** Through its 500+/OpenCode provider layer (docs-level, not enumerated in README).
- **Compaction:** Inherits OpenCode's context compaction (fork — README does not state it; treat as inherited, not independently verified).
- **Subagents:** Multiple specialised agents + marketplace agents (README); true parallel subagent orchestration is a docs-level claim, not README-verified.
- **Verification/eval:** Self-checking loop + automated PR code-review product (README).
- **Limits/budgets:** "Open pricing… pay the model provider's rate with zero markup" (README); no hard in-tool budget cap documented in README. Autonomous CI mode: `kilo run --auto` auto-approves all permission prompts (README — flag the risk when recommending).

### 10. Gemini CLI — google-gemini/gemini-cli
- **What:** Google's open-source terminal Gemini agent — **now maintained for enterprise Gemini Code Assist workflows on Google Cloud only** (README banner).
- **⚠️ Status change (README, verified):** Free individual access and Google AI Pro/Ultra (Google One) users were **moved to Antigravity CLI on June 18, 2026**; this repo serves Code Assist Standard/Enterprise licences and Code Assist for GitHub; it is "not optimized for Gemini 4+" and "not for model benchmarks".
- **Agent loop:** ReAct-style terminal loop with built-in tools, headless mode (`-p`, `--output-format json` / `stream-json`) for scripting (README).
- **Tool model:** Built-in file-system, shell, web fetch/search tools + **MCP servers** + custom extensions/commands; `GEMINI.md` context files (README).
- **Session persistence:** **Checkpointing** — "Save and resume conversations" (README docs list); token caching documented.
- **Provider/auth:** **OAuth — "Sign in with Google"** (Option 1), Gemini API key (Option 2), or **Vertex AI** via Google Cloud credentials (Option 3) (README). Google-only model family — **no Bedrock, no Azure, no third-party models**.
- **Compaction:** Conversation checkpointing/compression is in the linked docs (docs-level); README itself lists checkpointing and token caching, not a named compaction feature.
- **Subagents:** Not a README feature of this (enterprise-maintenance) line; multi-agent work is positioned in Antigravity CLI instead (README table).
- **Verification/eval:** Telemetry/monitoring, sandboxing, trusted-folders execution policies are its enterprise controls (README docs list). Explicitly **not** to be used for benchmarking Gemini models (README).
- **Limits/budgets:** Bounded by Code Assist licence / API / Vertex quotas and billing, not an in-tool budget knob (README).

### 11. OpenCode — anomalyco/opencode (formerly sst/opencode)
- **What:** "The open source AI coding agent" — TUI + desktop app (beta), client/server architecture; **230,263 stars — the most-starred project in this survey** (API).
- **Agent loop:** Two primary agents switchable with Tab — **build** (default, full access) and **plan** (read-only: denies file edits, asks permission before bash) — plus custom agents (README + docs).
- **Tool model:** Built-in file/glob/grep/bash/web tools, todo lists, snapshots with undo/redo, MCP tools, skills, plugin custom tools (docs/search).
- **Session persistence:** Server-side sessions stored in a local SQLite DB (`~/.local/share/opencode/opencode.db`); credentials also live in that DB in v2 (docs/search).
- **Provider/auth:** **Widest auth story in the set** (docs/search): `/connect` / `opencode auth login` support **API keys, OAuth, and provider auth commands**, multiple saved accounts per provider with switching. **AWS Bedrock via the native AWS credential chain** (profiles, env keys, web identity, `AWS_BEARER_TOKEN_BEDROCK`); **Azure via API key or Microsoft Entra ID (`az login`)**; **Google Vertex via ADC (`gcloud auth application-default login`)**; even a Claude Agent provider that reuses your Claude Code login. 75+ providers via the models.dev catalogue + local models (Ollama/LM Studio/vLLM).
- **Compaction:** Yes — context compaction is a built-in capability (docs/search).
- **Subagents:** Yes — built-in **general** subagent (README: "used internally and can be invoked using `@general`"), plus explore/scout subagents in docs.
- **Verification/eval:** Permissions system (plan agent is read-only by policy), snapshots/undo; no benchmark/eval harness.
- **Limits/budgets:** No hard dollar budget documented; cost visibility per session in TUI (docs-level).

### 12. Amp — NOT OPEN SOURCE (verified honestly)
- **Verification:** `gh api repos/sourcegraph/amp` → **404 Not Found**; a search of the Sourcegraph org's repos returns no Amp repo. Multiple independent sources agree: **Amp is proprietary/closed source — no public source repository, no published licence** (docs/search).
- **What it is:** A frontier terminal-first coding agent (CLI + editor extensions + web/mobile, shared "threads"). Built inside **Sourcegraph**, then **spun out as an independent company (Amp Frontier Corporation) in December 2025**. The npm package moved from `@sourcegraph/amp` to `@ampcode/cli`.
- **Model/auth model:** Historically **no BYOK and no user model choice** — Amp routes across Anthropic/OpenAI/Google models itself and bills model costs at **zero markup for individuals** (plus a free tier reported at ~$10/day in credits). Later changes reportedly added BYOK providers (incl. Bedrock, Azure Foundry) — treat exact current pricing/terms as time-sensitive and check ampcode.com directly.
- **Notable design points (secondary sources):** persistent shareable threads; remote execution machines ("orbs") that keep working after you disconnect; subagents in its manual; **no approval prompts before tool execution by default**.
- **Verdict:** Exclude from any open-source shortlist. It competes with these tools as a product, but on a closed, cloud-metered basis — the opposite end of the spectrum from OpenCode.

---

## Cross-cutting matrices

### OAuth / subscription login vs API keys

| OAuth / subscription login | API-key (BYOK) only | Account / gateway |
|---|---|---|
| **Codex CLI** — Sign in with ChatGPT (Plus/Pro/Business/Edu/Enterprise) (README) | goose, Rig, Aider, SWE-agent, OpenHands, Cline | **Kilo Code** — Kilo account, no key needed to start, 500+ models at provider rates (README) |
| **Gemini CLI** — Sign in with Google (now Code Assist licence holders) (README) | | **OpenCode** — both: API keys **and** OAuth **and** ambient cloud credential chains, multi-account (docs) |
| **OpenCode** — OAuth methods per provider + reuses Claude Code login (docs) | | Amp — Amp account/credits (closed) |
| Rig CLI — `/login` "sign in or save an API key" (README, mechanism unspecified) | | |

### AWS Bedrock / Azure support

| Project | Bedrock | Azure |
|---|---|---|
| goose | ✅ Named in README (85+ providers incl. Amazon Bedrock) | Via provider list (not named) |
| OpenCode | ✅ Native AWS credential chain (docs) | ✅ API key or Entra ID via `az login` (docs) |
| Cline | ✅ Named in README provider table | ✅ "Azure / GCP Vertex" named in README |
| Rig | ✅ Dedicated `rig-bedrock` crate (README) | Not named in README |
| Kilo Code | Via 500+ model / OpenCode-derived provider layer (docs-level) | Via provider layer (docs-level) |
| Aider / SWE-agent / OpenHands | Via LiteLLM-style provider layer (docs-level, not README-verified) | Via provider layer (docs-level) |
| Codex CLI | Not verified in this survey (OpenAI-first) | Not verified in this survey |
| Gemini CLI | ❌ Google only | ❌ Google only (Vertex is its enterprise route) |
| Amp | Reported added as BYOK (2026, secondary sources) | Reported added as BYOK (secondary sources) |

### Cost budgets & loop limits

| Project | Hard budget / limit |
|---|---|
| **SWE-agent / mini-swe-agent** | ✅ Explicit and best-documented: per-instance cost limit (default $3.00), total cost limit, per-instance call limit; step limit in config |
| Codex CLI | Plan usage limits (OAuth) or raw API spend (key); no in-tool $ cap in README |
| Gemini CLI | Licence/API/Vertex quotas; no in-tool $ cap in README |
| Aider | Per-session cost display (docs-level); no hard cap in README |
| Cline | Per-task cost display (docs-level); no hard cap in README |
| goose, Rig, OpenHands, Kilo, OpenCode | **No dollar budget knob documented** in the material checked — runaway-loop protection rests on approvals, step/iteration settings (where present), or the user's own provider limits |

### Compaction, subagents, persistence at a glance

| Project | Compaction | Subagents | Session persistence |
|---|---|---|---|
| goose | ✅ First-class composable operation (oi-kit) | Not in README | ✅ Saved state / resumable conversations |
| Codex CLI | ✅ Summarise-turn compaction (source-verified via search) | Docs-level | ✅ Resumable sessions |
| Rig | Plugin (`rig-fold`) | Not headline | ✅ `rig-memory` saved conversations; record/replay cassettes |
| Aider | ❌ Repo map instead | ❌ | Chat + **git commits** |
| OpenHands | ✅✅ Condenser pipeline, LLM-summarising default | ✅ Delegation/automations | ✅ Persisted conversations across backends/containers |
| SWE-agent | Context windowing (internal) | ❌ (reviewer/retry only) | Trajectory files (batch, not interactive) |
| Cline | Internal context management | ✅✅ Multi-agent teams + scheduled agents | ✅ Checkpoints + persistent team/schedule state |
| Roo Code | (historical) | (historical) | — **archived** |
| Kilo Code | Inherited from OpenCode | Specialised agents + marketplace | OpenCode-derived + cloud |
| Gemini CLI | Checkpointing (docs) | ❌ (moved to Antigravity) | ✅ Checkpointing / resume |
| OpenCode | ✅ Built-in | ✅ `general` + explore/scout | ✅ SQLite-backed server sessions |
| Amp | Not public | ✅ (per its manual, secondary sources) | ✅ Shared threads (cloud) |

---

## Bottom-line observations

1. **Two of the twelve are not safe "active open-source" picks as named:** Roo Code is archived/shut
   down, and Amp was never open source at all (and is now an independent company, not Sourcegraph).
2. **Only Codex CLI and Gemini CLI offer a true subscription OAuth login as the primary path** —
   and Gemini CLI's OAuth path now only serves paid Code Assist organisations. OpenCode is the
   only open harness that treats OAuth, API keys and ambient cloud credentials (Bedrock chain,
   Azure Entra, Vertex ADC) as equal first-class auth methods.
3. **Explicit money limits are a research-harness feature, not a product feature:** SWE-agent's
   $3-default per-instance cost/call limits have no equivalent documented in any of the daily-driver
   tools surveyed.
4. **Context compaction has converged on LLM summarisation with pinned head + intact tail**
   (OpenHands condensers, Codex `compact.rs`, OpenCode, goose's oi-kit operation) — Aider is the
   outlier, avoiding the problem with a repo map instead of a growing transcript.
5. **The centre of gravity has shifted from "agent" to "agent platform":** OpenHands is now a
   control plane that hosts *other* agents (incl. Codex, Gemini CLI, OpenCode, Pi) over ACP, goose
   ships its runtime (oi-kit) as a library, Cline ships an SDK, and Kilo's CLI is an OpenCode fork —
   the loop itself is commoditising; persistence, auth, providers and orchestration are the moats.
