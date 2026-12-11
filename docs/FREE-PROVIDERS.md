# Free-tier providers

Several providers serve real models at $0 within a rate/day
allowance. They are a good way to run the harness — workers,
critics, judges, routers — without a paid key, as long as you
respect what "free" costs: small allowances, possible prompt
logging, and terms that often limit use to evaluation.

Allowances below were verified in December 2026. Free tiers
change often — check the provider's own page before relying on
a number. The catalogue (`src/spec.rs`) and pricing table
(`src/pricing.rs`) carry the same facts: catalogued free models
report $0 labelled "free tier", paid models on the same
provider stay price-unknown, and nothing is ever priced by
guessing.

## Ranked

Recommended order for a first free setup: **Groq →
OpenRouter → SambaNova**. Groq's allowance is the most usable
for agent loops; OpenRouter adds model variety; SambaNova is a
small extra pool. The rest have catches that make them second
choices, listed honestly below.

| # | Provider | Allowance (Dec 2026) | Card? | Catalogued models | Privacy / training | Terms |
|---|---|---|---|---|---|---|
| 1 | Groq (`groq`) | Per model: 30 RPM, 1,000 RPD, 8K TPM, 200K TPD | No | `openai/gpt-oss-120b`, `openai/gpt-oss-20b`, `qwen/qwen3.8-27b` | Check current policy before sending sensitive code | Free tier; Llama models left it in Aug 2026 |
| 2 | OpenRouter (`openrouter`) | 20 RPM, 50 RPD (1,000 RPD after $10 lifetime credits) | No | `openrouter/free`, `nvidia/nemotron-3-ultra-550b-a55b:free`, `google/gemma-4-31b-it:free` | Free providers may log prompts | `:free` models only; paid models bill normally |
| 3 | SambaNova (`sambanova`) | Per model: 20 RPM, 20 RPD, 200K TPD | No | `gpt-oss-120b`, `gemma-4-31b-it` | Check current policy | Preview / evaluation terms |
| 4 | Google Gemini (`gemini`) | Free tier on the Flash/Hydrogen-class models | No | `gemini-4-hydrogen`, `gemini-3.5-flash-lite` | **Free-tier prompts/outputs may be used to improve Google's products** | Paid tier removes the training use |
| 5 | Mistral (`mistral`) | Experiment plan: ~1 req/s, 500K TPM, 1B tokens/month | No (phone verification) | `mistral-large-latest`, `codestral-latest`, `devstral-latest` | **Trains on your data unless you opt out** | Evaluation only |
| 6 | Cloudflare Workers AI (`custom`) | 10,000 Neurons/day | No | Via custom base URL (below) | Check current policy | Account-scoped endpoint |
| 7 | Cerebras (`cerebras`) | $5 trial credit, 30-day expiry; 5 RPM, 1M TPD | **Yes** | `gpt-oss-120b`, `qwen-3.8-27b` | Check current policy | A trial, not a standing free tier — priced as unknown, not $0 |
| 8 | NVIDIA NIM (`nvidia`) | Developer program, ~40 RPM | No | `nvidia/nemotron-3-ultra-550b-a55b` | Check current policy | **Prototyping only** — priced as unknown, not $0 |
| — | Cohere (`cohere`) | Trial key | No | `command-a-03-2025`, … | Check current policy | **Evaluation only** |

## Warnings, plainly

- **Training on free data:** Mistral's Experiment plan trains
  on your data unless you opt out, and Google's Gemini free
  tier may use prompts and outputs to improve its products.
  Do not send private code or secrets through either. The
  same caution applies anywhere prompts may be logged —
  OpenRouter's free providers may log them.
- **Evaluation / prototyping only:** Cohere trial keys,
  NVIDIA NIM developer access, Mistral Experiment, and
  SambaNova's preview terms are not production licenses.
  Read the terms before building anything commercial on them.
- **Cerebras is a trial:** $5 of credit, a card on file, and a
  30-day expiry. Useful, but it ends; the harness prices it
  as unknown rather than pretending it is free forever.
- **Allowances bind fast in agent loops.** Groq's 8K
  tokens/minute and OpenRouter's 50 requests/day are the real
  limits, not the model quality. A long autonomous run will
  hit them. When a *daily* allowance is exhausted, the
  harness classifies the 429 as a quota stop and ends the run
  as `waiting_human` with the provider's own words recorded,
  instead of retrying pointlessly; a per-minute limit stays
  retryable.
- **Model ids move.** Free catalogues rotate (Groq dropped
  Llama from free in Aug 2026). If a catalogued id starts
  returning 404, check the provider's model list and pass the
  current id with `--model`.

## Setup

You create the account and the key yourself, on the
provider's site. The key reaches the harness through an
environment variable or the credential store — never paste a
key into a chat, an issue, or the repo.

```bash
# 1. Groq — first choice
export GROQ_API_KEY=<your key>
oah run --provider groq --model openai/gpt-oss-120b "summarise src/"

# 2. OpenRouter — free models and the free router
export OPENROUTER_API_KEY=<your key>
oah run --provider openrouter --model openrouter/free "summarise src/"

# 3. SambaNova — small extra pool
export SAMBANOVA_API_KEY=<your key>
oah run --provider sambanova --model gpt-oss-120b "summarise src/"
```

Or store a key once instead of exporting it:
`oah auth set-key groq --from-env GROQ_API_KEY` (see
[docs/AUTH.md](AUTH.md)). `oah models` shows each provider,
its catalogued models, and which are free tier.

Mixing free providers is where they shine: a `gpt-oss-120b`
worker on Groq with a `qwen/qwen3.8-27b` critic keeps the
cross-family critic rule satisfied at $0, because family
follows the model on multi-vendor hosts.

### Cloudflare Workers AI

Cloudflare's OpenAI-compatible endpoint embeds your account
id in the URL, so there is no fixed catalogue entry. Use the
custom provider with a base-url override:

```bash
export OAH_CUSTOM_API_KEY=<your Cloudflare API token>
oah run --provider custom \
  --base-url https://api.cloudflare.com/client/v4/accounts/<account_id>/ai/v1 \
  --model <model id from Cloudflare's catalogue> "summarise src/"
```

Cost reports as unknown for custom endpoints — the harness
does not invent a price for a URL it cannot verify.
