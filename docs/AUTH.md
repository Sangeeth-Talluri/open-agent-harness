# Authentication

OpenAgentHarness talks to every major LLM provider, and each provider's
ecosystem has its own way of handing out credentials. This document is
the map: for every provider, where `oah` looks for a credential, in what
order, and how to set it up.

## The resolution chain

For every provider, the first hit wins:

1. **Config file** — an `api_key` in `oah.toml` (discouraged; prefer the
   options below, and keep the file permission-restricted if you use it).
2. **Environment variable** — the provider's standard variable (table
   below).
3. **Credential store** — `~/.config/oah/auth.json`, always written with
   `0600` permissions. Holds API keys (`oah auth set-key`), OAuth tokens
   (`oah auth login`, refreshed automatically), or AWS keys.
4. **Provider mechanisms** — the AWS credential chain (Bedrock),
   Microsoft Entra ID (Azure), Google Application Default Credentials
   (Gemini).
5. **None** — only Ollama (local) runs without a credential.

Secrets are never printed, logged, or included in traces. `oah auth
status` reports only *that* a credential exists and where it came from.

```bash
oah auth status              # every provider: source or "not configured"
oah auth list                # what's in the credential store
oah auth logout anthropic    # remove a stored credential
oah auth set-key deepseek --from-env DEEPSEEK_API_KEY
```

## API keys

| Provider | Env var(s) | Notes |
|---|---|---|
| Anthropic | `ANTHROPIC_API_KEY` | Or OAuth login (below). |
| OpenAI | `OPENAI_API_KEY` | Used by `openai` and `openai-responses`. |
| Google Gemini | `GEMINI_API_KEY`, `GOOGLE_API_KEY` | Or ADC / OAuth (below). Sent as `x-goog-api-key`. |
| AWS Bedrock | `AWS_BEARER_TOKEN_BEDROCK` | A Bedrock API key; otherwise the AWS chain (below) is used. |
| Azure OpenAI | `AZURE_OPENAI_API_KEY` | Sent as the `api-key` header. Or Entra ID (below). |
| Mistral | `MISTRAL_API_KEY` | |
| Cohere | `COHERE_API_KEY` | |
| xAI | `XAI_API_KEY` | |
| DeepSeek | `DEEPSEEK_API_KEY` | |
| Groq | `GROQ_API_KEY` | Free tier: see [FREE-PROVIDERS.md](FREE-PROVIDERS.md). |
| Cerebras | `CEREBRAS_API_KEY` | Trial credit; see [FREE-PROVIDERS.md](FREE-PROVIDERS.md). |
| SambaNova | `SAMBANOVA_API_KEY` | Free tier (preview terms); see [FREE-PROVIDERS.md](FREE-PROVIDERS.md). |
| NVIDIA NIM | `NVIDIA_API_KEY` | Developer program, prototyping only; see [FREE-PROVIDERS.md](FREE-PROVIDERS.md). |
| Together | `TOGETHER_API_KEY` | |
| Fireworks | `FIREWORKS_API_KEY` | |
| OpenRouter | `OPENROUTER_API_KEY` | |
| Perplexity | `PERPLEXITY_API_KEY` | |
| Ollama | `OLLAMA_API_KEY` | Optional; local servers usually need none. |
| Custom endpoint | `OAH_CUSTOM_API_KEY` | With `--base-url` / config `base_url`. |

Any of these can also be stored: `oah auth set-key <provider>` reads the
key from stdin (or `--from-env VAR`) and writes it to the store.

## OAuth 2.0 (authorization code + PKCE)

```bash
oah auth login anthropic      # Claude subscription
oah auth login openai-codex   # ChatGPT subscription (Codex)
oah auth login gemini         # Google — needs your own OAuth client (below)
```

The command prints an authorize URL, you approve in the browser, and
paste back the code (or the full redirect URL). The harness runs the
PKCE exchange, stores `access_token` + `refresh_token` + expiry in the
credential store, and refreshes automatically when a token is expired.

For Anthropic, paste the code exactly as the callback page shows it —
including the part after the `#`. That second half is the login
`state`: Anthropic's token endpoint requires it echoed in the
exchange (which is a JSON POST — the endpoint rejects form-encoded
bodies), and oah splits and sends it for you. A code copied from an
earlier login attempt is rejected by oah with an explanation before
anything is sent, so run the login again and paste the fresh code.
No client secret is needed for Anthropic/Codex: the client IDs are the
providers' public first-party CLI client IDs (the same ones their own
CLIs use), which is exactly what PKCE is designed for.

- **Anthropic**: authorize at `claude.ai/oauth/authorize`, token exchange
  at `console.anthropic.com/v1/oauth/token`. API calls with the token
  follow the Claude Code OAuth request contract (reverse-engineered from
  Claude Code and verified by several independent implementations):
  the token as an `Authorization` Bearer header, `anthropic-beta:
  claude-code-20250219,oauth-2025-04-20`, a `claude-cli/<version>`
  user-agent with `x-app: cli`, `?beta=true` on the Messages URL, and
  the system prompt as an array of text blocks whose first block is
  exactly `You are Claude Code, Anthropic's official CLI for Claude.`
  (oah's own system prompt follows as the second block). Without that
  shape the Messages API rejects OAuth calls — a plain-string system
  prompt gets Sonnet/Opus rejected (429), and no system prompt at all
  is a 400. API-key requests are unaffected: `x-api-key`, string system
  prompt, no extra headers. The `openai-codex`
  provider targets the Codex backend (`chatgpt.com/backend-api/codex`,
  Responses API); the ChatGPT account id from the id_token is stored and
  sent as the `chatgpt-account-id` header.
- **Google**: Google requires a per-application OAuth client, so create a
  *Desktop app* client in Google Cloud Console and set
  `OAH_GOOGLE_CLIENT_ID` / `OAH_GOOGLE_CLIENT_SECRET` before
  `oah auth login gemini`. Most users will prefer an API key or ADC.

### TLS trust: webpki roots + your OS certificate store

Every HTTPS call the harness makes (OAuth exchange and refresh,
provider APIs, cloud credential endpoints, remote MCP) goes through
one shared client (`crate::http`) whose trust store is the bundled
Mozilla webpki roots **plus** the operating system's native root
store. That union is what makes login work on machines behind SSO /
corporate TLS-inspection proxies, whose CA exists only in the OS
store: with webpki roots alone the handshake to
`console.anthropic.com` fails with an invalid-peer-certificate
(UnknownIssuer) error before the token request is ever sent. The
webpki roots are always kept, so a bare container with an empty OS
store still works.

If a login or refresh does fail, the terminal now prints the full
error chain — the operation, then each underlying cause on its own
line — so the real reason is visible: an endpoint rejection reads
`token endpoint returned 400: … invalid_grant …`, while a trust
problem names the certificate error instead.

## AWS Bedrock: the AWS credential chain + SigV4

With no Bedrock API key set, `oah` resolves AWS credentials the way the
AWS SDKs do:

1. `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN`
2. The shared credentials/config files (`~/.aws/credentials`,
   `~/.aws/config`), profile from `AWS_PROFILE` (default `default`)
3. **SSO**: if the profile has `sso_start_url` / `sso_account_id` /
   `sso_role_name`, the cached access token in `~/.aws/sso/cache` is
   exchanged via the SSO portal's GetRoleCredentials call (run
   `aws sso login` first)
4. **IMDSv2** instance-role credentials on EC2

Region: `AWS_REGION` / `AWS_DEFAULT_REGION`, the profile's `region`, or
`us-east-1`. Requests to the Bedrock Converse API are signed with a
from-scratch **SigV4** signer (`src/cloud.rs`), verified in the test
suite against AWS's documented signing example. You can also store AWS
keys directly (`oah auth set-key bedrock` stores an API key; AWS keys
can be placed in the store by hand as a `{"type":"aws", …}` entry).

## Azure OpenAI: API key or Microsoft Entra ID

Set the resource in config:

```toml
[azure]
endpoint = "https://my-resource.openai.azure.com"
deployment = "gpt-5"          # defaults to the model name
api_version = "2024-10-21"
```

Auth order: `AZURE_OPENAI_API_KEY` / stored key first (sent as the
`api-key` header). Otherwise Entra ID, tried in order:

1. **Client credentials** — `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`,
   `AZURE_CLIENT_SECRET` → token for
   `https://cognitiveservices.azure.com/.default`
2. **Azure CLI** — `az account get-access-token` (i.e. your `az login`)
3. **Managed identity** — the IMDS endpoint, only when
   `OAH_AZURE_USE_MSI=1` (opt-in so non-Azure machines never hang on the
   metadata endpoint)

Entra tokens are sent as `Authorization: Bearer`.

## Google: API key, ADC, or OAuth

Auth order: `GEMINI_API_KEY` / `GOOGLE_API_KEY` / stored key → **ADC** →
stored OAuth tokens (from `oah auth login gemini`).

ADC is read from `GOOGLE_APPLICATION_CREDENTIALS` or
`~/.config/gcloud/application_default_credentials.json`
(`gcloud auth application-default login`). Both ADC shapes are
supported:

- **authorized_user** — the refresh token is exchanged at
  `oauth2.googleapis.com/token`.
- **service_account** — a signed RS256 JWT (claims scoped to
  cloud-platform + generative-language) is exchanged via the JWT bearer
  grant.

The same adapter targets Vertex AI by overriding the base URL, since
ADC/OAuth tokens are sent as Bearer tokens.

## Fake provider (tests and demos)

`--provider fake --script examples/script.json` runs the loop against a
scripted provider — no network, no keys. It exists so the harness's
plumbing (and your own CI) can be verified without spending tokens. It
does not simulate model intelligence.
