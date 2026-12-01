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

## Quickstart

```bash
# Build (Rust stable, via rustup)
cargo build --release
export PATH="$PWD/target/release:$PATH"

# Give it a credential (any one provider is enough)
export ANTHROPIC_API_KEY=...          # or: oah auth login anthropic
oah doctor                            # check the setup

# Run a task
oah run "Find the TODO comments in src/ and summarise them by file"

# Interactive chat with a resumable JSONL session
oah chat

# Verify a change — honest checks, then the revert test
oah verify
oah verify --revert-test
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
  reported as **unknown**, never as $0.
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
  teach us things mocks cannot.
- **Not a sandbox.** Tools run with your permissions. The human-only
  gate is a policy boundary, not OS isolation — run untrusted tasks in
  a container or VM.
- **Compaction is extractive, not an LLM summary** — it cannot
  hallucinate, but it is less rich than a model-written summary.
- **Bedrock streaming** (Converse event-stream) and **Responses-API
  streaming** are not implemented; those surfaces use the documented
  single-response path.
- **No CI workflow yet**: the maintainer's `gh` token lacks the
  `workflow` scope, so `.github/workflows` cannot be pushed from here —
  the same known blocker as the sister repos. `cargo test` is the gate;
  44 tests pass locally (35 unit + 9 integration).

## Development

```bash
cargo test            # 44 tests: loop, tools, gate, verify, providers (mock), auth, SigV4
cargo run --example demo
```

Contributions welcome — see [CONTRIBUTING.md](CONTRIBUTING.md). The
design research behind this project lives in
[docs/LANDSCAPE.md](docs/LANDSCAPE.md) and [docs/research/](docs/research/).

## License

MIT — see [LICENSE](LICENSE).
