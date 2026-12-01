# Changelog

## 0.1.0 — 2026-11-30

First release.

- **Agent loop** (tokio): model → tools → repeat, with streaming
  (Anthropic, OpenAI Chat), JSONL session persistence and resume,
  deterministic context compaction, and subagents (`task` tool) with
  their own context/step caps and nested traces.
- **Tools**: bash (argv or shell form, timeouts), read, write, edit
  (exact-match), grep, glob, ls — all results budget-capped.
- **Providers** (18 catalogue entries, 5 wire formats): Anthropic
  (Messages), OpenAI (Chat Completions + Responses), OpenAI Codex
  backend, Google Gemini, AWS Bedrock (Converse), Azure OpenAI,
  Mistral, Cohere, xAI, DeepSeek, Groq, Together, Fireworks,
  OpenRouter, Perplexity, Ollama, custom OpenAI-compatible endpoints,
  and a scripted fake provider for tests/demos.
- **Auth frameworks for every provider**: credential-resolution chain
  (config → env → 0600 credential store → provider mechanisms);
  OAuth 2.0 + PKCE login for Anthropic and Codex-style OpenAI, plus
  bring-your-own-client Google OAuth, with automatic refresh; the full
  AWS credential chain (env, shared files, SSO cache, IMDS) with a
  from-scratch SigV4 signer; Azure Entra ID (client credentials,
  Azure CLI, managed identity); Google ADC (authorized-user and
  service-account flows). `oah auth login|status|list|logout|set-key`.
- **Harness-engineering controls**: attempt limits, consecutive- and
  same-failure circuit breakers, token/cost budgets (unknown price
  stays unknown), spec gate, human-only list enforced in the tool
  layer, cross-family critic with a startup invariant, honest checks
  with checked-counts and a canary self-test, and the revert test
  (`oah verify --revert-test`).
- **Traces** in OpenAgentEval's canonical format, verified by grading
  an exported trace with the real `oae replay` CLI.
- **Research**: docs/LANDSCAPE.md (field survey with verified numbers,
  pi/oh-my-pi study, harness-engineering literature synthesis) and
  docs/GAPS.md (each gap mapped to its closing feature).
- 44 tests pass (35 unit + 9 integration against mock HTTP servers).
  No real model calls were made during development — no API keys
  exist in the dev environment; see the README's honest limits.
