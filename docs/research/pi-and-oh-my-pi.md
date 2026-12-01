# Pi and Oh-My-Pi — a source-level study for a new Rust harness

Researched: 2026-11-30 (EST) / 2026-12-01 (UTC)
Method: `gh api` for repo metadata, and READMEs / docs / key source files read via the
GitHub contents API (`packages/coding-agent/docs/*.md`, `packages/agent/src/agent-loop.ts`,
`packages/coding-agent/src/core/tools/*`, `packages/agent/src/types.ts`, etc.).
No third-party code was run.

> **Naming / move warning — read this first.** `github.com/badlogic/pi-mono` no longer
> resolves under that name. It redirects to **`github.com/earendil-works/pi`**
> (Earendil Works is Mario Zechner's company). npm scope changed the same way:
> `@mariozechner/pi-*` → `@earendil-works/pi-*`. Any pin, link, or install script that
> still says `badlogic/pi-mono` is stale, even though oh-my-pi's own README still links
> to it that way.

---

## 1. Pi

### 1.1 Verified facts

| Field | Value (gh api, 2026-12-01 ~02:16 UTC) |
|---|---|
| Repo | `earendil-works/pi` (formerly `badlogic/pi-mono`) |
| Stars | **124,932** |
| Forks | 16,164 |
| Open issues | 313 |
| License | **MIT** |
| Primary language | TypeScript (~39.4 MB of TS in the languages API; next is HTML ~3.6 MB, then small Swift/C#/JS/CSS/Python/C tails for native/terminal helpers) |
| Created | 2025-08-09 |
| Last push | 2026-12-01T02:11:14Z — i.e. actively developed, pushed the same day this was checked |
| Latest release | **v1.7.0**, published 2026-11-27 |
| Runtime requirement | Node.js ≥ 22.19 (installers can install it); also runnable via Nix (`nix run github:earendil-works/pi/stable`) |
| Tagline (repo description) | "AI agent toolkit: unified LLM API, agent loop, TUI, coding agent CLI" |
| Governance quirk | New issues/PRs from new contributors are **auto-closed by default**; maintainers review the auto-closed queue daily. Long-term planning lives in RFCs at rfc.earendil.com, not in open GitHub discussion. |

### 1.2 Package architecture — a layered monorepo, not one CLI

This is the single most important structural fact about pi: the CLI is the *top* of a
stack of independently usable libraries.

Current `packages/` (from `gh api …/contents/packages`):

| Package | Role |
|---|---|
| `packages/ai` (`@earendil-works/pi-ai`) | Unified multi-provider LLM API: streaming, tool calls, auth/OAuth, model catalog, token + cost accounting. Usable standalone. |
| `packages/agent` (`@earendil-works/pi-agent-core`) | The agent runtime: the loop, tool execution, state, event streaming. Usable standalone / embeddable. |
| `packages/coding-agent` (`@earendil-works/pi-coding-agent`) | The `pi` CLI product: sessions, compaction, extensions, skills, prompts, modes (interactive / print / JSON / RPC / SDK), TUI wiring. |
| `packages/tui` (`@earendil-works/pi-tui`) | Retained-mode terminal UI with differential rendering — a standalone TUI library. |
| `packages/telemetry` | Vendor-neutral telemetry contracts, reference adapter, conformance tests, typed schemas. |
| `packages/durable` | Durable conversation / task / document runtime. |
| `packages/chord` | Object runtime for apps across processes: contracts, documents, store, links, plugins with hot reload, HTTP, workers, web + terminal clients. |
| Plus (present in tree, not in the README package table) | `codemode`, `env`, `evals`, `mcp`, `schema` |

Layering rule worth copying: **provider layer knows nothing about agents; agent layer
knows nothing about terminals or sessions on disk; the coding-agent layer owns product
policy.** Each layer is published separately, so OpenClaw (the best-known downstream)
can consume the runtime without taking the CLI.

Four entry surfaces, all over the same agent + session machinery
(`docs/how-pi-works.md`): interactive TUI, print mode (`-p`), JSON mode (agent events as
JSONL), RPC mode (JSONL commands on stdin, responses/events on stdout), plus the
in-process TypeScript SDK.

### 1.3 The agent loop

Source: `packages/agent/src/agent-loop.ts` (~950 lines) + `packages/agent/README.md`.

Shape — a classic ReAct loop, deliberately small enough to read in one sitting:

```
prompt()
  └─ agent_start
     └─ outer loop (while true):                 # continues for queued follow-ups
          └─ inner loop (while hasMoreToolCalls || pending steering messages)
               ├─ prepareRequest                # hook: rebuild canonical context
               ├─ transformContext()            # optional prune / inject
               ├─ convertToLlm()                # AgentMessage[] → provider Message[]
               ├─ stream provider response      # text + thinking + tool calls, delta events
               ├─ execute tool batch
               ├─ finishTurn                    # hook: {action:"end"|"continue"} | undefined
               └─ turn_end { message, toolResults }
     └─ agent_end
```

Design details that are *not* obvious from the outside:

- **Two message types, one bridge.** Internally everything is an `AgentMessage`
  (extensible by declaration merging — apps can add custom roles). Only
  `user | assistant | toolResult` may reach a model. `transformContext` (optional,
  for pruning/compaction/injection) runs first, then the required `convertToLlm`
  filters/translates. This is what lets UI-only and extension messages live in the
  same transcript as model messages without polluting requests.
- **The transcript owns the system prompt and the tool loadout.** The leading system
  message *is* the prompt; later system messages patch it by named `sections`
  (`null` removes a section) and declare `toolsAdded` / `toolsRemoved`. Before every
  request the loop diffs the executable tool set against what the transcript declares
  and announces any change in a system message. There is no separate prompt-state
  store to get out of sync — replaying the transcript reconstructs prompt + tools.
  This is an elegant answer to "how do I persist a mid-session prompt/tool change?"
- **Steering vs follow-up queues — two distinct interruption semantics.**
  *Steering* messages are polled between turns and inject while the agent is still
  working; *follow-up* messages wait until the agent would naturally stop, then keep
  it going (that's the outer `while(true)`). Each queue has a mode:
  `"one-at-a-time"` (default) or `"all"`. `continue()` has carefully specified
  behaviour for assistant-tail vs non-assistant-tail transcripts.
- **Tool execution: parallel by default, with sequential preflight.** Tool calls in
  one assistant message are *prepared* (args validated, `beforeToolCall` run)
  sequentially, then allowed tools run concurrently; `tool_execution_end` fires in
  completion order, but the persisted `toolResult` messages are emitted in the
  assistant's original source order. If *any* tool in a batch declares
  `executionMode: "sequential"`, the whole batch degrades to sequential.
  File-mutating tools are additionally serialised through a `file-mutation-queue.ts`
  so parallel calls can't interleave writes to the same file.
- **Termination is cooperative, not budgeted.** A tool result (or a blocking
  `beforeToolCall`, or an `afterToolCall` override) may return `terminate: true` —
  but the loop only stops early when **every** finalized result in the batch sets it.
  Mixed batches continue. `finishTurn` can force `{action:"end"}` or
  `{action:"continue"}` (a context-only extra request); error/aborted responses are
  hard exits and ignore `finishTurn`. The docs explicitly warn: returning
  `"continue"` unconditionally from `finishTurn` *"creates an endless loop"* — the
  core trusts the hook author.
- **Hooks on the critical path:** `beforeToolCall` (after arg validation; can block
  and attach a reason + `terminate`), `afterToolCall` (can override result content /
  details / `isError` / `terminate`), `prepareRequest` (rebuild context immediately
  before each provider call), `finishTurn` (see above). `message_end` processing is
  a barrier: `beforeToolCall` always sees state that already includes the assistant
  message that requested the call.
- **Events are the UI contract.** `agent_start/end`, `turn_start/end`,
  `message_start/update/end`, `tool_execution_start/update/end`. Subscribers are
  awaited in registration order, and `prompt()` does not settle until awaited
  `agent_end` listeners finish — so persistence/telemetry hooks can't be raced past.
- **Thinking levels** are first-class state: `off | minimal | low | medium | high |
  xhigh | max`, with configurable per-level token budgets for token-based providers
  (defaults in the agent README example: 128 / 512 / 1024 / 2048).

### 1.4 Tool set — deliberately tiny, and how tools are defined

Default *coding* loadout is **four tools**. The full built-in set is eight.
Source: `packages/coding-agent/src/core/tools/index.ts`.

```ts
type ToolName = "read" | "bash" | "powershell" | "edit" | "write" | "grep" | "find" | "ls";

createCodingTools()    = read, bash, edit, write          // the default
createReadOnlyTools()  = read, grep, find, ls
createAllTools()       = all eight (powershell replaces/augments bash on Windows)
```

| Tool | Notes from source |
|---|---|
| `read` | Text + images (jpg/png/gif/webp/bmp sent as attachments). Output truncated to **2,000 lines or 50 KB, whichever first** (`truncate.ts`: `DEFAULT_MAX_LINES = 2000`, `DEFAULT_MAX_BYTES = 50*1024`); `offset`/`limit` for paging through large files. |
| `write` | Create / overwrite whole file. |
| `edit` | Exact-text replacement. Every `edits[].oldText` **must exactly and uniquely match** a non-overlapping region of the original file; multiple disjoint edits in one call; overlapping/nearby changes must be merged by the model. No fuzzy matching, no line numbers. (This strictness is exactly the failure mode oh-my-pi's hashline was built to fix — see §2.) |
| `bash` | Shell command, combined stdout+stderr, same 2,000-line / 50 KB truncation with the full output spilled to a file (`full_output_path`) when truncated. `timeout` is optional, in seconds, with **no default timeout**; a maximum exists and is enforced, invalid/non-finite/≤0 timeouts throw. |
| `powershell` | Windows counterpart to `bash`. |
| `grep` / `find` / `ls` | Read-only search/discovery; only in the read-only/all sets, not in the default coding set — under the default loadout the model is expected to use `bash` for search. |

Tool definition shape (`packages/agent/src/types.ts`, `AgentTool`):

- A tool is a plain object: `name`, `label`, `description`, `parameters` (**any JSON
  Schema object**; in practice authored with **TypeBox**, whose types give `execute()`
  its statically-typed args), optional `executionMode`, and
  `execute(toolCallId, params, signal, onUpdate, ctx)` → `AgentToolResult`
  (`content`, `details`, optional `terminate`).
- Tool results carry structured `details` alongside model-visible `content`, so the
  TUI/telemetry can use data the model never sees.
- Output truncation is a *shared utility*, not per-tool improvisation — every tool
  that can emit unbounded output goes through the same head/tail truncation with a
  spill-to-file escape hatch.

Two extra "tools" exist outside the default set, registered **inactive** by built-in
extensions and activatable via `defaultTools` settings (`docs/settings.md`):
`codemode` (run code that calls tools, with an inline token budget for tool
declarations — default 3,000 estimated tokens — and `searchTools()` discovery for
the rest) and `tool_search`. This is pi's answer to tool-list bloat: keep the
advertised schema surface small, discover the long tail on demand.

**Explicitly NOT built in** (README, stated as philosophy, not omission):
sub-agents, plan mode, permission pop-ups, built-in to-dos, background bash.
*"Pi ships with powerful defaults but skips features like sub-agents and plan mode.
Ask Pi to build what you want, or install a package that does it your way."*

### 1.5 Sessions — JSONL, but a tree, not a log

Source: `docs/session-format.md`, `docs/sessions.md`, `docs/how-pi-works.md`.

- **Yes, JSONL.** One JSON object per line, at
  `~/.pi/agent/sessions/--<path>--/<timestamp>_<session-id>.jsonl`
  (working-directory path munged into the folder name). `--no-session` for ephemeral
  runs; `--session-dir` / `PI_CODING_AGENT_SESSION_DIR` / `sessionDir` setting to
  relocate.
- **Every entry is a tree node:** `{ type, id (usually 8-char hex), parentId, timestamp }`.
  Current format is **version 3** (v1 linear → v2 tree → v3 renamed `hookMessage` role
  to `custom`); older files auto-migrate on load. The *active branch* is the path from
  the root to the current leaf, and only that path becomes model context.
- **Entry types:** `session` (header, not a tree node), `message`, `model_change`,
  `thinking_level_change`, `usage`, `compaction`, `context_edit`, `branch_summary`,
  `custom` (extension state, *not* in model context), `custom_message` (extension
  message that *is* in model context).
- **Branching is in-file and cheap:** `/tree` moves the leaf inside the same file
  (nothing is deleted); `/fork` creates a new session file from an earlier user
  message; `/clone` copies the active branch to a new file. Leaving a branch can
  generate a **branch summary** that is attached to the branch you enter, so
  abandoned work survives as a summary rather than vanishing or polluting context.
- **`context_edit` entries are a genuinely nice primitive:** append-only edits that
  change only *future model context* for one earlier entry (`replacement: null` =
  omit it) while leaving raw history, UI, exports and accounting untouched. Edits are
  branch-relative — navigate before the edit and the original contribution reappears.
  Pi uses this itself for overflow recovery (omit the failed attempt, then compact).
- System prompt/tool state is persisted *as messages* (see §1.3), including inside
  compaction checkpoints, so a resumed session replays to exactly the prompt and
  tool set it had.
- `/export` → HTML or JSONL; `/share` uploads (Radius artifact if configured, else a
  private GitHub gist). Docs warn repeatedly that sessions can contain file contents,
  command output and exposed credentials — review before sharing.

### 1.6 Context management / compaction

Source: `docs/compaction.md` (a full reference doc, unusually thorough).

- **Trigger:** `contextTokens > contextWindow − reserveTokens`, with
  `reserveTokens = 16,384` by default. Checked between turns (after tool results are
  appended, inside `prepareNextTurn`), before a new user prompt, and as a recovery
  path after a provider context-overflow error or an early `stopReason: "length"` —
  the latter gets **one** compact-and-retry attempt.
- **Cut point:** walk backwards accumulating token estimates until
  `keepRecentTokens = 20,000` (default) of recent history is retained. Cuts land on
  user / assistant / bash-execution / custom message boundaries — **never on a tool
  result**, which must stay with its call. If a single user-message span exceeds the
  keep budget, the turn is *split*: two summaries (history + turn prefix) are
  generated and merged.
- **Summary:** an LLM call with a structured format, fed the *previous* summary as
  iterative context on repeat compactions. Default summaries cumulatively track
  `readFiles` / `modifiedFiles` in the entry's `details`. Summarization requests
  disable prompt-cache writes (one-off prompts won't be reused).
- **Non-destructive:** the `CompactionEntry` stores `summary`, `firstKeptEntryId`,
  `tokensBefore`, a full system-prompt/tool checkpoint, and the summary call's own
  `usage`. Original entries stay in the file; only the rebuilt model context changes.
- **Manual + hookable:** `/compact [instructions]` focuses the summary.
  Extensions get `session_before_compact` (can cancel or supply a custom summary),
  `session_compact`, `session_compact_failed`. Either auto-compaction or manual
  compaction can be disabled/configured per model (`compaction.modelOverrides`).
- **Cache warming** is treated as a context-economics feature in its own right:
  `cacheWarming: off | streaming | idle` (default `idle`, up to 30 min between runs),
  only when the model declares a cache lifetime *and* Pi estimates ≥ $0.05 of avoided
  cache-miss cost. Warming usage counts toward session totals but never enters context.

### 1.7 Extension / plugin model — the actual product strategy

Source: `docs/extensions.md` (~159 KB — the largest doc in the repo; that size is
itself the finding).

- Extensions are **TypeScript modules loaded into the pi process**, discovered from
  `.pi/extensions/` (project, trust-gated) and `~/.pi/agent/extensions/` (global),
  or shipped in Pi packages. The factory receives an `ExtensionAPI`:
  `pi.on(event, handler)`, `pi.registerTool()`, `pi.registerCommand()`,
  `pi.registerShortcut()`, `pi.registerFlag()`, `pi.registerProvider()`,
  `pi.registerVirtualModel()`, `pi.registerMcpServer()`, `pi.registerMessageRenderer()`,
  `pi.registerEntryRenderer()`, `pi.registerToolRenderer()`, `pi.appendEntry()`,
  `pi.sendMessage()` / `pi.sendUserMessage()`, `pi.exec()`, `pi.setModel()`,
  `pi.setActiveTools()`, session control (`newSession`, `fork`, `navigateTree`,
  `switchSession`, `reload`), and more.
- **Tools can be registered at any time** — at load, in `session_start`, inside a
  command handler — and become active immediately in the running session without a
  reload. Tools can be registered inactive (`defaultActive: false` / non-direct
  exposure) and activated on demand.
- **The event surface is enormous and middleware-shaped.** Lifecycle, session
  (`session_start`, `session_before_switch/fork/tree/compact`, `session_shutdown`),
  agent (`before_agent_start`, `agent_start/end`, `agent_before_settle`,
  `agent_settled`), turn/message, tool (`tool_call`, `tool_result`,
  `tool_execution_start/update/end`), context (`context`, `context_with_system`),
  provider (`before_provider_headers`, `before_provider_request`,
  `after_provider_response`, `provider_stream_event`, `cache_warming_decision`),
  model/thinking selection, `user_bash`, `input`, `project_trust`,
  `resources_discover`, `mcp_servers_change`. Handler composition semantics are
  specified: some events mutate in place, others chain transformations in
  registration order. `tool_call` handlers can block (`{block, reason, terminate}`);
  `tool_result` handlers chain like middleware and can rewrite results.
- **Pi Packages** bundle extensions + skills + prompt templates + themes and are
  distributed via **npm or git** (`pi install / remove / update / list / config`).
  Packages run with full system access — the docs say so in plain language.
- **Skills** follow the now-standard pattern: a directory with instructions +
  supporting files; only the *description* is in the system prompt, full instructions
  load on demand. **Prompt templates** expand editor input into reusable messages.
  **MCP** is supported (`packages/mcp`, `.pi/mcp.json`, `registerMcpServer`) but is
  a resource/extension concern, not core-loop machinery.
- **Project trust** gates loading of project resources (`.pi/settings.json`,
  `.pi/mcp.json`, `.pi/extensions|skills|prompts|themes`, `.pi/SYSTEM.md`,
  project `.agents/skills`): decision order is CLI `--approve/--no-approve` →
  a `project_trust` extension handler → saved decision for the closest ancestor
  directory (`~/.pi/agent/trust.json`) → global `defaultProjectTrust` (default
  `"ask"`). Non-interactive modes can't prompt, so `ask`/`never` means *skip* unless
  overridden. Crucially, trust only gates *resource loading* — see §1.9.

### 1.8 Providers, auth, cost/token tracking

Providers (`docs/providers.md`, `docs/models.md`, `packages/ai`):

- **Dozens of built-in providers.** The env-var table alone lists ~35 single-key
  providers: Anthropic, OpenAI, DeepSeek, Google Gemini, Mistral, Groq, Cerebras,
  xAI, OpenRouter, Vercel AI Gateway, GitHub Copilot, NVIDIA NIM, Hugging Face,
  Fireworks, Together, Baseten, MiniMax (+CN), Moonshot (+CN), Kimi for Coding,
  Qwen Token Plan (team/individual, global/CN), Xiaomi MiMo (+ token plans),
  ZAI coding plans, OpenCode Zen/Go, Meta, Ant Ling, Radius (Earendil's own gateway),
  TypeSafe decision models — plus specially-configured ones: **Azure OpenAI,
  Amazon Bedrock** (ambient AWS credentials / bearer token / profiles),
  **Google Vertex AI** (ambient credentials), Cloudflare Workers AI, and local
  llama.cpp (only currently-loaded router models are listed).
- **Wire protocols** are abstracted in `pi-ai` (`anthropic-messages`,
  OpenAI completions/responses families, Google generative/Vertex, Bedrock
  converse-stream, etc.). Custom providers come from `models.json` (any
  OpenAI-compatible endpoint, `baseUrl` overrides to proxy a built-in) or from an
  extension when custom streaming/discovery/auth is needed.
- **Model catalog** is bundled, then overlaid with fresher data from pi.dev at
  runtime (cached for offline use; `pi update --models` forces a refresh; Nix builds
  pin a catalog revision). The catalog carries capabilities, context limits and
  **prices**, which is what makes local cost estimation possible.
- **Subscriptions as auth:** `/login` runs OAuth/browser/device flows (or API-key
  entry) and stores credentials in `auth.json`. Documented subscription routes
  include Anthropic Claude Pro/Max, OpenAI ChatGPT Plus/Pro, GitHub Copilot, and
  Google Gemini CLI / Antigravity. Credential precedence: runtime `--api-key` →
  stored `auth.json` → `models.json` apiKey → environment / ambient cloud creds.
  A stored key may be a **`!command`** — pi runs it on first use and caches stdout
  for the process lifetime, so secret managers work without keys on disk.
- **Beyond chat:** `pi-ai` also exposes image-generation models and **"decision"
  (classifier) models** — typed choice/bool/score answers with probabilities
  (TypeSafe Jev, Cloudflare Clef, OpenAI Decisions API, Copilot-hosted models).
  Unusual, and a hint at where Earendil wants the API layer to go.

Cost / token tracking:

- Every assistant message carries a `Usage` object:
  `{ input, output, cacheRead, cacheWrite, totalTokens, cost: { input, output,
  cacheRead, cacheWrite, total, totalFromProvider? } }`.
- `cost.total` is **provider-reported when available** (`totalFromProvider: true`,
  e.g. OpenRouter's billed amount) and otherwise **estimated from catalog rates**;
  the per-component costs remain catalog estimates and may not sum to a
  provider-reported total. The distinction is preserved in the data rather than
  hidden — good practice.
- Non-message usage (compaction summaries, branch summaries, cache warming) is
  recorded as `usage` entries / on the generating entry and **counts toward session
  totals** without entering model context. `/session` reports the current file, ID,
  message count, token usage and cost. Optional notices surface cache misses,
  cache-warming cost, and compaction/branch-summary cost.
- `packages/telemetry` adds span/metric conventions (`pi.ai.cost` in USD with
  provider/model attributes, stop reasons, cache counters).
- **But: tracking is accounting, not control.** There is no spend cap, token budget,
  or cost-based stop anywhere in the settings or loop (see §1.9).

### 1.9 Limits, circuit breakers, safety — the thin part

| Concern | What pi actually has |
|---|---|
| Max turns / steps | **None in the core loop.** The outer loop is `while (true)`; it ends when the model stops calling tools, queues drain, the user aborts, an error is unrecoverable, or a hook/tool forces termination. |
| Max cost / tokens per run | **None.** Usage is measured and displayed, never enforced. |
| Retry | Agent-level retry for transient failures: `retry.enabled` (default on), `maxRetries = 3`, `baseDelayMs = 2,000`, exponential backoff capped at `maxAgentDelayMs = 60,000`. Provider-level retries default to **0** (deliberately — provider retries delay pi's own quota/usage-limit handling), provider request timeout defaults to the HTTP idle timeout. |
| Overflow recovery | One compact-and-retry attempt after a context-overflow / early-length stop (§1.6). If recovery compaction fails or is cancelled, no retry is scheduled. |
| Tool output bounds | 2,000 lines / 50 KB per tool result, with spill-to-file for bash. Bash has no default timeout (caller-set, max enforced). |
| Permissions / sandbox | **Explicitly none built in.** README: *"Pi does not include a built-in permission system for restricting filesystem, process, network, or credential access. By default, it runs with the permissions of the user and process that launched it."* `docs/security.md` is candid: project trust is **not** a security boundary, content in the folder can prompt-inject the model, and watching the transcript "does not create a security boundary." Recommended mitigations are external: Gondolin extension (built-in tools routed into a local micro-VM while pi/auth stay on host), plain Docker, or OpenShell policy sandbox. |
| Human approval | None by default — no permission pop-ups, by design. An extension *can* block tool calls via `tool_call` / `beforeToolCall`, but nothing shipped in core requires a human for any class of action. There is no concept of a human-only action list. |
| Supply chain | Genuinely strong, and worth noting because it's rare: direct deps pinned exact, `min-release-age=2` in `.npmrc`, lockfile commits blocked by pre-commit unless explicitly allowed, installs with `--ignore-scripts`, installer uses a generated install-lock pinning transitive deps, CI runs `npm audit` + `npm audit signatures`. |

---

## 2. Oh-My-Pi (`omp`)

### 2.1 Verified facts

| Field | Value (gh api, 2026-12-01 ~02:05 UTC) |
|---|---|
| Repo | `can1357/oh-my-pi` (author: Can Bölük; "Built by Stencil Labs") |
| Stars | **40,232** |
| Forks | 4,690 |
| Open issues | 1,331 |
| License | **MIT** (copyright Zechner / Bölük / Stencil Labs) |
| Created | 2025-12-31 |
| Last push | 2026-12-01T00:58:50Z |
| Latest release | **v19.4.0**, published 2026-11-30 — near-daily release cadence (v19.x by its first birthday) |
| Languages | TypeScript ~75.8 MB **and Rust ~32.5 MB** (languages API), plus Python ~3.8 MB and small Go/Nix/Shell tails |
| Runtime | **Bun only** (README install: `bun ≥ 1.4.4`; no Node path) — a hard fork from pi's Node ≥22.19 |
| Install | `curl -fsSL https://omp.sh/install \| sh` (prebuilt binary, SHA-256 checked), Homebrew tap, `bun install -g @oh-my-pi/pi-coding-agent`, Nix, mise, PowerShell |
| Self-description | "⌥ Coding agent with the IDE wired in." / "The Pi you love, with batteries included." |

Repo shape: 17-ish TS packages (`agent`, `ai`, `catalog`, `coding-agent`, `tui`,
`natives`, `mnemopi`, `snapcompact`, `collab-web`, `metaharness`, `wire`, `omptype`,
`utils`, `stats`, `browser-relay`, …) plus first-party Rust crates under `crates/`,
built with Bazel + Cargo, shipped as a single CLI binary.

### 2.2 What it adds over pi

Omp is not a thin fork — it inverts pi's philosophy. Where pi's README boasts about
what it *leaves out*, omp's boasts about what is *already in the box*
(README headline numbers: **60+ providers · 31 built-in tools · 14 LSP ops ·
28 DAP ops · ~80k lines of Rust core**).

**Tools: 4/8 → 31.** Built-in set (README tool reference; several are setting-gated
and off by default — marked †):

- *Files & search:* `read` (also: directories, archives, SQLite, PDFs, notebooks,
  URLs, `ssh://`, and 16 internal `://` schemes), `write`, `edit` (**hashline** —
  see below), `ast_edit`, `ast_grep` (50+ tree-sitter grammars), `grep`, `glob`.
- *Runtime:* `bash` (in-process shell, background jobs, PTY), `eval` (persistent
  Python **and** JavaScript cells whose code can call back into the agent's own
  tools over a loopback bridge).
- *Code intelligence:* `lsp` (diagnostics, navigation, symbols, **renames wired
  into every write** via `workspace/willRenameFiles`, code actions), `debug`
  (a real **DAP** debugger driver: breakpoints, stepping, frames, variables —
  lldb/dlv/debugpy), `security_scan`†.
- *Coordination:* `task` (subagents), `wait`, `todo`, `ask` (mid-turn HTML-form
  questions to the user).
- *Desktop & web:* `browser` (Puppeteer/CDP, plus a relay that can adopt the user's
  real Chrome tabs), `computer` (host desktop control: windows, screenshots, native
  input, accessibility tree, clipboard), `web_search` (25 backends, see below),
  `github`† (gh CLI ops), `generate_image`†, `tts`†.
- *Memory & skills:* `checkpoint`†, `rewind`† (context time-travel: prune
  exploration, keep a report), `retain` / `recall` / `reflect` / `memory_edit`†
  (curated cross-session memory; backends: local, Hindsight, or its own `mnemopi`),
  `learn` (capture a lesson, optionally promote it to a skill), `manage_skill`.

Signature additions, in roughly descending order of originality:

1. **Hashline edits.** `read` returns lines anchored by content hash; `edit` points
   at anchors instead of re-typing exact text. Stale anchors are *rejected before
   anything is written* instead of corrupting the file. This directly attacks pi's
   exact-match `edit` failure loop; omp's README cites large measured effects
   (Grok 4 Fast −61% output tokens; Grok Code Fast 1 pass rate 6.7% → 68.3% on their
   edit benchmark) — vendor numbers, but the mechanism is sound and the benchmark
   package (`typescript-edit-benchmark`) is in the repo.
2. **First-class subagents.** `task` fans out into **isolated worktrees**, each
   worker with its own tool surface; results come back as **schema-validated typed
   objects** the parent reads by path (`agent://<id>/findings.0.path`), not prose to
   parse. An Agent Hub UI shows every worker's live transcript, activity and usage,
   and lets the user steer, revive or kill a worker without aborting the parent.
   Inter-agent messaging (`wait`, peer DMs) is built in.
3. **An advisor model.** A second model in the `advisor` role reads *every turn* the
   main agent takes, on its own context, and injects notes inline — aside, concern,
   or hard blocker. This is the closest thing either project has to built-in
   verification (see §3.3 for its limits).
4. **Time-traveling stream rules (TTSR).** User rules stay dormant until a regex
   matches the *streaming* output; then the stream is aborted mid-token, the rule is
   injected as a system reminder, and generation retries from the same point.
   Injections survive compaction. Zero context tax when not triggered.
5. **A Rust native core (~80k lines by the README's per-crate table).** Crates
   (current names): `omp-shell` (~38k — an embedded bash 5.3 engine with persistent
   sessions and **58 in-process coreutils** incl. `jq`, `sed`, `sort`, `xargs`),
   `omp-natives` (~25k — grep via the `grep-*` crates, PTY, diff, syntect
   highlighting, SIXEL image rendering, BPE token counting, desktop control, HTML→
   Markdown), `omp-xfs` (~11.4k — parallel ignore-aware walker shared by grep/glob),
   `omp-iso` (~3.3k — copy-on-write workspace isolation: APFS clones, btrfs/zfs
   reflinks, overlayfs, ProjFS, rcopy), `omp-ast` (~2.9k), `omp-voice` (~1k).
   Motivation stated plainly: other harnesses shell out to `rg`/`grep`/`bash` that
   may not exist (especially on Windows, where omp runs natively with no WSL) and
   pay fork/exec on every call.
6. **Preview-then-accept for structural edits.** `ast_edit` stages a proposed
   change; nothing touches disk until a separate `resolve "<reason>"` step turns it
   into an Accept card — atomic, all-or-nothing. Conflict resolution is similarly
   productised: each merge conflict is a `conflict://N` URL, resolved by writing
   `@theirs` / `@ours` / `@base`.
7. **GitHub (and everything) as a filesystem.** Sixteen internal schemes —
   `pr://`, `issue://`, `agent://`, `skill://`, `ssh://`, `conflict://`, … —
   resolve inside the *same* `read`/`grep`/`glob` tools, instead of a zoo of
   `gh_*_view` tools with separate schemas for the model to learn.
8. **Code review and commit as products.** `/review` spawns dedicated reviewer
   subagents and returns a ship/no-ship verdict with issues ranked P0–P3 and
   confidence-scored. `omp commit` reads the tree via git tools and splits changes
   into atomic, dependency-ordered commits with validated messages (cycles rejected
   before anything is written; lock files excluded).
9. **Collaboration.** `/collab` puts a live session on a relay with a link/QR;
   read-write pairing or read-only view links; frames sealed client-side so the
   relay never sees keys.
10. **Interop greediness.** It ingests other harnesses' project state in native
    shape: `AGENTS.md`, `CLAUDE.md`, `.claude/` skills/commands/MCP, Codex
    `.codex/config.toml` + skills, OpenCode `opencode.json`, `.agents/` — while
    (deliberately) never reading other tools' *home-directory* config.

**Providers & auth:**

- **60+ providers, ~1,000 models**, organised by **nine model roles** —
  `default`, `smol` (cheap subagent fan-out), `slow` (deep reasoning), `plan`,
  `commit`, `vision`, `task`, `advisor`, `tiny` — each independently assignable,
  cyclable with Ctrl+P, swappable mid-session.
- Provider breadth exceeds pi's: frontier APIs and gateways (Anthropic, OpenAI,
  Gemini, Vertex, xAI, DeepSeek, Mistral, Groq, Cerebras, SambaNova, Fireworks,
  Together, Bedrock, Azure, OpenRouter, Vercel/Cloudflare gateways, ~25 more),
  **coding-plan subscriptions** (Cursor, GitHub Copilot, GitLab Duo, Devin, Kiro,
  Kimi Code, MiniMax/Qwen/Z.AI/Xiaomi coding plans, OpenCode Go/Zen, …), and local
  servers (Ollama, LM Studio, llama.cpp, vLLM, LiteLLM, Bifrost).
- Auth: OAuth for the subscription providers (`/login` attaches the plan), API keys,
  ambient/local (key optional). Routing extras pi doesn't have: **per-role and
  per-model fallback chains** (`retry.fallbackChains` — on 429/quota, the next model
  takes over the rest of the turn, restored on cooldown), **round-robin credentials**
  per provider with session affinity and per-credential backoff, and **path-scoped
  model sets** (`enabledModels`/`disabledProviders` entries scoped to a `path:`
  prefix). Custom OpenAI-compatible providers are declared in
  `~/.omp/agent/models.yml` (YAML, not pi's JSON).
- It also ships its own **auth gateway/broker** (accepts OpenAI/Anthropic/Responses
  wire formats and translates through its streaming layer; shares credentials across
  machines) — per third-party source review. One red flag from that same review
  worth recording: a `claude-code-fingerprint.ts` that **impersonates Claude Code's
  request fingerprint** to spend Anthropic OAuth coding-plan credentials. Effective,
  but it is exactly the kind of provider-ToS-grey mechanism a new harness should
  treat as a liability, not a feature to copy.
- `web_search` is a subsystem of its own: **25 backends** (Perplexity, Exa, Tavily,
  Brave, Kagi, Jina, Firecrawl, DuckDuckGo, SearXNG, … plus keyless/browser ones)
  walked as an `auto` chain, with site-aware extraction (GitHub, registries, arXiv,
  Stack Overflow, docs sites → structured Markdown with anchors) and vuln lookups
  against NVD / OSV / CISA KEV rather than blog summaries.

**Entry points:** interactive TUI, one-shot (`-p`), Node SDK
(`createAgentSession`, same shape as pi's), RPC over stdio (NDJSON, plus an
`rpc-ui` variant), and **ACP** (Agent Client Protocol, for Zed and other editors —
where destructive tools *do* get gated by the editor's `session/request_permission`).
Sessions, branching, extensions and slash commands are inherited from pi's design
and extended (e.g. `/vibe` director mode driving persistent read-only worker
sessions, `/fresh` to reset wedged provider stream state without touching the
transcript).

### 2.3 What omp does *not* fix

For all its surface area, omp inherits pi's core posture on the hard governance
questions: no spend/turn budget enforced by the loop, no mandatory verification
gate before "done", no revert/undo discipline for agent edits as a *requirement*
(hashline + preview-accept reduce bad edits; they don't prove good ones), and no
human-only action boundary in the terminal surface (permission prompts appear
mainly where ACP imposes them). The advisor and `/review` are *advisory* — the
main agent "sees the note and course-corrects, **or tells you why it won't**."

---

## 3. Lessons for a new Rust harness

### 3.1 Borrow these (pi's design, proven at 125k stars)

1. **Layer the stack and publish the layers separately.** `ai` (providers) →
   `agent-core` (loop) → `coding-agent` (product) → `tui`. In Rust this maps
   cleanly to a Cargo workspace: `harness-ai`, `harness-core`, `harness-cli`,
   `harness-tui` (ratatui). Downstream embedders (the OpenClaw effect) are the
   distribution channel — design the core's API as if a stranger's product depends
   on it, because one will.
2. **Make the loop boring, small, and event-emitting.** One file, one
   `while` structure, a typed event enum for every state change, subscribers
   awaited at `agent_end`. If the loop can't be read in one sitting, every other
   feature gets harder to debug. Rust: an `async` loop emitting events over a
   broadcast channel; keep it under ~1k lines by pushing policy into hooks.
3. **Separate `AgentMessage` from provider `Message`, with an explicit
   transform-then-convert pipeline.** This is what makes custom message types,
   context editing, and provider portability possible without transcript forks.
4. **Persist sessions as an append-only JSONL *tree*, not a linear log and not a
   database.** `id`/`parentId` per entry, active branch = path to leaf, branching
   and forking free, compaction non-destructive, human-inspectable with `jq`,
   trivially streamable/shareable. Add pi's refinements: entry types for
   model/thinking changes, `usage` entries that count toward totals but not
   context, `custom` (state, no context) vs `custom_message` (state + context),
   and **`context_edit`** (append-only, branch-relative redaction/replacement of
   what the *model* sees, without falsifying history).
5. **Let the transcript own the system prompt and tool loadout** (named sections,
   patched by later system messages; tools announced by diff). Replay = state.
   No side-channel prompt store to desynchronise on resume/fork/compact.
6. **Two interruption queues, not one.** Steering (inject at next turn boundary)
   vs follow-up (run after natural stop), each `one-at-a-time | all`. Users feel
   the difference immediately; it's cheap to implement early and painful to retrofit.
7. **Tool contract: JSON-Schema params (schemars in Rust), typed `details`
   beside model-visible `content`, per-tool `executionMode`, and a shared
   truncation utility** (pi: 2,000 lines / 50 KB, spill overflow to a file and
   return its path). Preflight sequentially, execute in parallel, persist results
   in source order, serialise same-file mutations through a queue.
8. **Compaction as a first-class, documented subsystem:** threshold =
   `window − reserve` (16k), keep-recent budget (20k), cut only on message
   boundaries (never orphan a tool result), structured summary fed its own
   predecessor, cumulative read/modified-file tracking, summary cost charged to
   the session, manual trigger with focusing instructions, hook to override.
   Plus branch summaries when abandoning a path, and one compact-and-retry on
   provider overflow.
9. **Hooks on the seams, middleware-shaped:** `before_tool_call` (block with
   reason), `after_tool_call` (rewrite), `prepare_request`, `finish_turn`,
   `before_compact`, `before_provider_request`. Pi's extension system is its
   ecosystem; in Rust, where in-process TS plugins aren't available, expose the
   same seams via (a) a WASM or subprocess/JSON-RPC plugin protocol, and/or
   (b) the RPC mode itself — but keep the *event vocabulary* identical in spirit.
10. **Keep the advertised tool surface small; discover the rest.** Pi's default
    is 4 tools; `codemode`/`tool_search` handle the long tail under a token
    budget for declarations. Every tool schema in every request is rent paid in
    context and in model confusion.
11. **Cost accounting with provenance:** per-message usage incl. cache
    read/write, `totalFromProvider` distinguishing billed truth from catalog
    estimates, non-conversation usage (summaries, cache warming) charged visibly.
    `/session`-style "where am I" reporting (file, id, messages, tokens, cost).
12. **Auth ergonomics:** precedence chain (runtime flag → stored creds → config →
    env → ambient cloud), `!command` credentials resolved lazily from a secret
    manager and cached per-process, OAuth device flows with paste-back for
    headless machines, subscription plans as first-class providers.
13. **Supply-chain discipline** (pi's is exemplary): pinned direct deps,
    minimum-release-age, `--ignore-scripts`-equivalent posture (in Rust: review
    `build.rs` deps), lockfile-change gating, signed-audit CI. Cheap to adopt on
    day one, nearly impossible to retrofit credibly.
14. **Candour as documentation:** pi's README states its non-features and its
    lack of a permission system in the first screenful. That honesty is a large
    part of why sophisticated users trust and extend it.

### 3.2 Borrow these from omp (where pi is too minimal)

15. **Hash-anchored edits.** Exact-match string replacement is the single largest
    source of wasted turns in pi-style harnesses. Content-hash line anchors with
    stale-anchor rejection (omp's hashline) — or, at minimum, line-anchored
    patches with a pre-apply hash check — should be the *default* edit primitive
    in a Rust harness, not an upgrade. Keep exact-match as the fallback.
16. **In-process native hot paths (the Rust dividend).** Omp needed ~80k lines of
    Rust bolted onto a TS host to get what a Rust harness gets for free: grep
    (the `grep-*`/`ignore` crates), glob/walk, diff, highlighting (syntect),
    PTY, token counting, and an embedded shell story. Don't shell out to `rg`
    and call it architecture; link it.
17. **Model roles, not a model.** `default / smol / slow / plan / advisor /
    commit / vision / task / tiny` with per-role fallback chains and
    round-robin credentials. Routing cheap work to cheap models is the only
    honest cost lever either project actually ships.
18. **Subagents done structurally:** isolated worktrees (omp's `pi-iso`:
    reflink/overlay copies), **schema-validated typed results** addressable by
    path, a hub view with per-worker cost/duration/transcript, and the ability
    to steer/kill one worker without killing the run. If you build subagents,
    build them like this or don't build them.
19. **Dormant-until-triggered rules (TTSR).** Regex-triggered mid-stream abort +
    rule injection + retry costs zero context until the model actually goes
    off-script, and survives compaction. A very cheap safety/correctness lever.
20. **Preview-then-accept for bulk/structural changes** (`ast_edit` staging +
    explicit resolve-with-reason) and **filesystem-shaped remote objects**
    (`pr://`, `issue://`, `agent://…` inside the tools the model already knows)
    instead of multiplying single-purpose tools.
21. **LSP (and DAP) as tools, with renames wired into writes.** "Everything your
    IDE knows, the agent knows" measurably reduces broken refactors. In Rust,
    driving language servers over JSON-RPC is native territory.
22. **Ingest rivals' project conventions** (`AGENTS.md`, `CLAUDE.md`, `.claude/`,
    `.codex/`, `opencode.json`) instead of demanding migration — adoption beats
    purity — while refusing to read other tools' *home* config.

### 3.3 Weaknesses / gaps in pi's design — do not inherit these

1. **No verification loop.** Nothing in pi checks that the work is *correct*:
   no test-run requirement, no build gate, no independent reviewer, no
   definition of "done" beyond the model stopping. The loop ends when the model
   *decides* it ends. Omp's advisor/`/review` are advisory and can be argued
   with. **For the new harness:** a first-class verify stage (run the project's
   checks; a result the loop must consume), and ideally a cross-family critic
   whose failure blocks completion rather than annotating it.
2. **No revert test / no undo discipline.** Pi relies on the user's git and on
   non-destructive *sessions* — but file edits themselves are applied live with
   no snapshot, no checkpoint-before-edit, and no mechanism to ask "if I revert
   this change, does the check that motivated it fail?" (the revert test that
   distinguishes a real fix from a coincidentally-green tree). Omp's worktree
   isolation and preview-accept narrow the blast radius but don't add the test.
   **Borrow instead:** snapshot/worktree per task, checkpoint entries in the
   session tree tied to filesystem state, and a revert-test step in verification.
3. **No human-only boundary.** Pi has *no* permission system at all (by design)
   and no category of action reserved to a human — pushes, publishes, sends,
   purchases, credential changes are all just `bash` calls the model may make
   unprompted. Extensions *could* block them, but core ships no such list and no
   approval UX. **For the new harness:** a built-in, non-extension human-only
   list (merge/publish/send/pay/credential & safety-rule changes) enforced in
   `before_tool_call`, with approvals that are scoped, expiring, and recorded
   as session entries.
4. **No budgets or circuit breakers.** No max turns, no max cost, no max
   wall-clock, no loop/repeat detection in the core loop — `while (true)` plus a
   documented way for a hook to create an endless loop. Retry exists (3×,
   backoff) but that's provider-failure handling, not runaway protection.
   Combined with parallel tool execution and (in omp) subagent fan-out, an
   unattended run's spend is bounded only by the provider's quota.
   **Add:** per-run turn/token/cost/wall-clock budgets with hard stops,
   repeated-identical-call detection, and subagent fan-out caps — as core
   settings, not extensions.
5. **Security posture is "bring your own sandbox."** Pi documents this honestly,
   but the *default* remains: full user permissions, in-process extensions with
   full access, project content that can prompt-inject, and a trust prompt that
   gates only resource *loading* (and is bypassed for context files, which load
   regardless). The gap between "we told you" and "you're protected" is where
   real users lose files and credentials. A Rust harness should default to a
   workspace-scoped capability model (fs roots, network allowlist, env
   scrubbing) with escalation as the opt-in, not isolation as the opt-in.
6. **Exact-match `edit` is a token furnace.** Unique-exact-match-or-fail, with
   the model re-typing context lines, is pi's most expensive primitive; omp's
   benchmarks (its own, but directionally credible) attribute double-digit
   pass-rate and >50% token differences to fixing exactly this.
7. **No built-in memory across sessions.** Pi sessions are complete but
   self-contained; nothing curates durable facts forward (omp bolted on
   retain/recall/learn + three backends, which tells you the demand is real).
   A new harness should design the memory layer's *write discipline* (what may
   be retained, project-scoping, invalidation) from the start, not the storage.
8. **No plan / todo state in core.** Deliberate in pi, but the consequence is
   that long-task coherence lives entirely in the context window — and is the
   first casualty of compaction. A persisted, session-entry-backed task list
   (omp's `todo`) that compaction is instructed to preserve is a small addition
   with outsized long-horizon benefits.
9. **Extension trust = total trust.** Pi packages from npm/git execute in-process
   with the user's full permissions; there is no capability scoping, signing, or
   permission manifest for extensions. Fine for a personal tool in 2025; a
   liability for anything team-deployed. (Omp inherits this, and adds its own
   grey-area credential-fingerprinting on top.)
10. **Governance / bus-factor concentration.** Auto-closed issues/PRs from new
    contributors, RFC-driven planning, and a single-company steward (Earendil)
    keep quality high but make the project's direction a dependency risk for
    anyone building *on* pi — one more argument for owning the core loop in the
    new harness and treating pi/omp as reference designs, not as a foundation.

### 3.4 One-paragraph verdict

Pi is the best public reference design for a *minimal, layered, embeddable* agent
harness: a ~950-line loop, a 4-tool default surface, tree-structured JSONL sessions,
non-destructive compaction, and an extension event system so complete that the
ecosystem builds the missing 90% itself. Its weaknesses are all of a piece with its
virtue — it refuses, on principle, to ship verification, budgets, permissions, or
any human-only boundary. Oh-my-pi proves both halves of that sentence: it shows how
much capability (hashline edits, LSP/DAP, worktree subagents, an advisor model,
25-backend search, a Rust native core) users actually want in the box, and it shows
that even a maximalist fork leaves the governance gaps — no enforced verification,
no revert test, no spend circuit breaker, no human-only list — essentially
untouched. A new Rust harness should copy pi's layering, session tree, compaction
and hook seams, steal omp's hashline/LSP/roles/worktree-subagent mechanics, and
differentiate precisely where both are empty: **verification that can block,
budgets that can stop, and boundaries a model cannot talk its way past.**

---

## Sources (all read directly, 2026-11-30/12-01)

- `gh api repos/earendil-works/pi` and `repos/can1357/oh-my-pi` (stars, forks,
  license, languages, pushed_at, releases) — `badlogic/pi-mono` redirects to the former.
- pi: root + `packages/coding-agent` + `packages/agent` + `packages/ai` READMEs;
  `packages/coding-agent/docs/{how-pi-works,session-format,sessions,compaction,
  extensions,providers,models,settings,security,packages,skills}.md`;
  `packages/agent/src/{agent-loop.ts,types.ts}`;
  `packages/coding-agent/src/core/tools/{index,read,bash,edit,truncate}.ts`.
- oh-my-pi: root README (full), repo/package/crate listings via gh api.
- Third-party colour (flagged as such in §2.2): EdwardAThomson/agent-reviews
  oh-my-pi review (auth-gateway and Claude-Code-fingerprint observations).
