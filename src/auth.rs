//! Authentication: the credential-resolution chain, the on-disk
//! credential store, and OAuth 2.0 authorization-code + PKCE flows.
//!
//! Resolution order for every provider (first hit wins):
//! 1. An explicit key in the harness config file.
//! 2. The provider's standard environment variable(s).
//! 3. The harness credential store (`~/.config/oah/auth.json`,
//!    mode 0600): a stored API key, or an OAuth token (refreshed
//!    automatically when expired).
//! 4. Provider-specific mechanisms: the AWS credential chain for
//!    Bedrock, Microsoft Entra ID for Azure, Application Default
//!    Credentials for Google.
//! 5. Local providers (Ollama) may run with no credential.
//!
//! Secrets are never printed and never logged. `oah auth status`
//! reports only *that* a credential exists and where it came from.

use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::cloud::{self, AwsCredentials};

/// Where a credential was found. Shown by `oah auth status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Config,
    Env(String),
    Store,
    AwsChain,
    AzureEntra,
    GoogleAdc,
    None,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Config => write!(f, "config file"),
            Source::Env(name) => write!(f, "env {name}"),
            Source::Store => write!(f, "credential store"),
            Source::AwsChain => write!(f, "AWS credential chain"),
            Source::AzureEntra => write!(f, "Microsoft Entra ID"),
            Source::GoogleAdc => write!(f, "Google ADC"),
            Source::None => write!(f, "none"),
        }
    }
}

/// A resolved credential, ready for a provider adapter to use.
#[derive(Debug, Clone)]
pub enum ResolvedCredentials {
    /// Sent as the provider's API-key header (or Bearer for
    /// OpenAI-style APIs).
    ApiKey(String),
    /// An OAuth / cloud access token, sent as `Authorization: Bearer`.
    BearerToken(String),
    /// AWS credentials for SigV4 signing (Bedrock).
    Aws(Box<AwsCredentials>),
    /// No credential (local endpoints).
    None,
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub credentials: ResolvedCredentials,
    pub source: Source,
}

/// One provider's entry in the credential store.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StoredCredential {
    ApiKey {
        key: String,
    },
    OAuth {
        access_token: String,
        #[serde(default)]
        refresh_token: Option<String>,
        /// Unix seconds when the access token expires (0 = unknown).
        #[serde(default)]
        expires_at: i64,
        #[serde(default)]
        account_id: Option<String>,
    },
    Aws {
        access_key_id: String,
        secret_access_key: String,
        #[serde(default)]
        session_token: Option<String>,
        #[serde(default)]
        region: Option<String>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CredentialStore {
    #[serde(default)]
    pub providers: BTreeMap<String, StoredCredential>,
}

pub fn config_dir() -> Result<PathBuf> {
    let dir = crate::paths::config_dir()
        .ok_or_else(|| anyhow!("no config directory for this platform"))?
        .join("oah");
    Ok(dir)
}

pub fn store_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("auth.json"))
}

impl CredentialStore {
    pub fn load() -> Result<Self> {
        Self::load_from(&store_path()?)
    }

    pub fn load_from(path: &PathBuf) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading credential store {}", path.display()))?;
        let store: CredentialStore = serde_json::from_str(&text)
            .with_context(|| format!("parsing credential store {}", path.display()))?;
        Ok(store)
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&store_path()?)
    }

    pub fn save_to(&self, path: &PathBuf) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        write_secret_file(path, &text)
    }

    pub fn get(&self, provider: &str) -> Option<&StoredCredential> {
        self.providers.get(provider)
    }

    pub fn set(&mut self, provider: &str, cred: StoredCredential) {
        self.providers.insert(provider.to_string(), cred);
    }

    pub fn remove(&mut self, provider: &str) -> bool {
        self.providers.remove(provider).is_some()
    }
}

/// Write a file containing secrets with owner-only permissions (0600)
/// on Unix. On other platforms the file is written normally.
pub fn write_secret_file(path: &PathBuf, contents: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("writing {}", path.display()))?;
        // If the file already existed with wider perms, tighten them.
        let mut perms = std::fs::metadata(path)?.permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o600);
        std::fs::set_permissions(path, perms)?;
        f.write_all(contents.as_bytes())?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------
// OAuth 2.0 authorization-code + PKCE
// ---------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct OAuthConfig {
    pub auth_url: &'static str,
    pub token_url: &'static str,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub scopes: &'static str,
    pub redirect_uri: &'static str,
    pub extra_auth_params: &'static [(&'static str, &'static str)],
    /// Whether the token endpoint expects the authorize-request `state`
    /// echoed back in the code exchange. Anthropic's does — its
    /// callback page hands the user a combined `code#state` string and
    /// the exchange is rejected as an invalid request without the
    /// state half. Standard OAuth servers (Codex, Google) reject or
    /// ignore unexpected fields, so they keep the plain RFC shape.
    pub exchange_includes_state: bool,
    /// Whether this provider's token endpoint expects a JSON body
    /// instead of the RFC 6749 form encoding. Anthropic's does: it
    /// sits behind the JSON-only API infrastructure and rejects a
    /// form-encoded body with `400 {"error":{"type":
    /// "invalid_request_error","message":"Invalid request format"}}`
    /// (observed live, 2026-12-03). Applies to both the code
    /// exchange and the refresh grant — same endpoint, same parser.
    /// Codex and Google are standard form endpoints and keep the
    /// form shape.
    pub token_request_json: bool,
}

/// OAuth client configurations for the providers whose ecosystems use
/// subscription OAuth login. The client IDs are the providers' public
/// first-party CLI client IDs (the same ones their own CLIs and other
/// open-source harnesses use); PKCE means no client secret is needed.
pub fn oauth_config(provider: &str) -> Option<OAuthConfig> {
    match provider {
        // Claude Code / Claude subscription login.
        "anthropic" => Some(OAuthConfig {
            auth_url: "https://claude.ai/oauth/authorize",
            token_url: "https://console.anthropic.com/v1/oauth/token",
            client_id: "9d1c250a-e61b-44d9-88ed-5944d1962f5e".to_string(),
            client_secret: None,
            scopes: "org:create_api_key user:profile user:inference",
            redirect_uri: "https://console.anthropic.com/oauth/code/callback",
            extra_auth_params: &[("code", "true")],
            exchange_includes_state: true,
            token_request_json: true,
        }),
        // Codex / ChatGPT subscription login.
        "openai-codex" => Some(OAuthConfig {
            auth_url: "https://auth.openai.com/oauth/authorize",
            token_url: "https://auth.openai.com/oauth/token",
            client_id: "app_EMoamEEZ73f0CkXaXp7hrann".to_string(),
            client_secret: None,
            scopes: "openid profile email offline_access",
            redirect_uri: "http://localhost:1455/auth/callback",
            extra_auth_params: &[
                ("id_token_add_organizations", "true"),
                ("codex_cli_simplified_flow", "true"),
            ],
            exchange_includes_state: false,
            token_request_json: false,
        }),
        // Google: the user supplies their own OAuth client (Google
        // requires a per-app client), via OAH_GOOGLE_CLIENT_ID /
        // OAH_GOOGLE_CLIENT_SECRET or the config file. Handled by
        // `google_oauth_config` below.
        _ => None,
    }
}

pub fn google_oauth_config(client_id: String, client_secret: String) -> OAuthConfig {
    OAuthConfig {
        auth_url: "https://accounts.google.com/o/oauth2/v2/auth",
        token_url: "https://oauth2.googleapis.com/token",
        client_id,
        client_secret: Some(client_secret),
        scopes: "https://www.googleapis.com/auth/generative-language https://www.googleapis.com/auth/cloud-platform",
        redirect_uri: "http://localhost:1455/auth/callback",
        extra_auth_params: &[("access_type", "offline"), ("prompt", "consent")],
        exchange_includes_state: false,
        token_request_json: false,
    }
}

/// Generate a PKCE (verifier, S256 challenge) pair.
pub fn pkce_pair() -> (String, String) {
    let raw = uuid::Uuid::new_v4().as_bytes().to_vec();
    let mut more = uuid::Uuid::new_v4().as_bytes().to_vec();
    let mut bytes = raw;
    bytes.append(&mut more);
    let verifier = URL_SAFE_NO_PAD.encode(&bytes); // 43 chars
    pkce_challenge(&verifier)
}

pub fn pkce_challenge(verifier: &str) -> (String, String) {
    let digest = Sha256::digest(verifier.as_bytes());
    (verifier.to_string(), URL_SAFE_NO_PAD.encode(digest))
}

pub fn build_authorize_url(cfg: &OAuthConfig, challenge: &str, state: &str) -> String {
    let mut pairs: Vec<(String, String)> = vec![
        ("response_type".into(), "code".into()),
        ("client_id".into(), cfg.client_id.clone()),
        ("redirect_uri".into(), cfg.redirect_uri.into()),
        ("scope".into(), cfg.scopes.into()),
        ("code_challenge".into(), challenge.into()),
        ("code_challenge_method".into(), "S256".into()),
        ("state".into(), state.into()),
    ];
    for (k, v) in cfg.extra_auth_params {
        pairs.push((k.to_string(), v.to_string()));
    }
    let qs = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{}?{}", cfg.auth_url, qs)
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl TokenResponse {
    pub fn into_stored(self) -> StoredCredential {
        // Codex puts the account id inside the id_token claims; the
        // caller may fill it in. Keep whatever arrived.
        StoredCredential::OAuth {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            expires_at: self.expires_in.map(|e| now_unix() + e).unwrap_or(0),
            account_id: self.account_id,
        }
    }
}

/// Render an error with its full cause chain, one cause per line.
/// Used at user-facing failure points so a failed login or refresh
/// names its real underlying cause — a TLS UnknownIssuer, an
/// `invalid_grant` from the endpoint, a DNS failure — instead of
/// only the top context line.
pub fn error_chain(err: &anyhow::Error) -> String {
    let mut out = err.to_string();
    for cause in err.chain().skip(1) {
        out.push_str("\n  caused by: ");
        out.push_str(&cause.to_string());
    }
    out
}

/// Build a token-endpoint request in the body format the
/// provider's endpoint parses: a JSON object for Anthropic (whose
/// endpoint rejects form bodies as "Invalid request format"), the
/// RFC 6749 form encoding for everyone else. The field set is
/// identical either way — only the encoding differs.
fn token_request(
    client: &reqwest::Client,
    cfg: &OAuthConfig,
    fields: &[(&str, &str)],
) -> reqwest::RequestBuilder {
    let req = client.post(cfg.token_url);
    if cfg.token_request_json {
        let mut map = serde_json::Map::new();
        for (k, v) in fields {
            map.insert(k.to_string(), serde_json::Value::String(v.to_string()));
        }
        req.json(&serde_json::Value::Object(map))
    } else {
        req.form(&fields)
    }
}

pub async fn exchange_code(
    client: &reqwest::Client,
    cfg: &OAuthConfig,
    code: &str,
    state: Option<&str>,
    verifier: &str,
) -> Result<TokenResponse> {
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", cfg.redirect_uri),
        ("client_id", cfg.client_id.as_str()),
        ("code_verifier", verifier),
    ];
    // Anthropic's token endpoint requires the authorize request's
    // state echoed here (the value after `#` in the pasted
    // `code#state` string); without it the exchange is rejected as
    // an invalid request. Other providers keep the RFC shape.
    if cfg.exchange_includes_state {
        if let Some(state) = state {
            form.push(("state", state));
        }
    }
    if let Some(secret) = &cfg.client_secret {
        form.push(("client_secret", secret.as_str()));
    }
    let resp = token_request(client, cfg, &form)
        .send()
        .await
        .context("OAuth code exchange request failed")?;
    parse_token_response(resp).await
}

pub async fn refresh_oauth(
    client: &reqwest::Client,
    cfg: &OAuthConfig,
    refresh_token: &str,
) -> Result<TokenResponse> {
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", cfg.client_id.as_str()),
    ];
    if let Some(secret) = &cfg.client_secret {
        form.push(("client_secret", secret.as_str()));
    }
    let resp = token_request(client, cfg, &form)
        .send()
        .await
        .context("OAuth refresh request failed")?;
    parse_token_response(resp).await
}

async fn parse_token_response(resp: reqwest::Response) -> Result<TokenResponse> {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!("token endpoint returned {status}: {text}"));
    }
    serde_json::from_str(&text).with_context(|| format!("parsing token response: {text}"))
}

// ---------------------------------------------------------------------
// The resolution chain
// ---------------------------------------------------------------------

pub struct Resolver {
    pub store: CredentialStore,
    pub store_dirty: bool,
    client: reqwest::Client,
}

impl Resolver {
    pub fn new(store: CredentialStore) -> Self {
        Resolver {
            store,
            store_dirty: false,
            client: crate::http::client(),
        }
    }

    /// Resolve credentials for a provider. `config_key` is an explicit
    /// API key from the harness config file (highest priority).
    pub async fn resolve(
        &mut self,
        provider: &str,
        config_key: Option<&str>,
    ) -> Result<Resolved> {
        if let Some(key) = config_key {
            if !key.is_empty() {
                return Ok(Resolved {
                    credentials: ResolvedCredentials::ApiKey(key.to_string()),
                    source: Source::Config,
                });
            }
        }
        let spec = crate::spec::spec(provider);
        if let Some(spec) = spec {
            for env_name in spec.api_key_envs {
                if let Ok(val) = std::env::var(env_name) {
                    if !val.is_empty() {
                        // Bedrock's bearer-token env is an API key for
                        // the Bedrock endpoint; AWS keys go through the
                        // AWS chain instead.
                        return Ok(Resolved {
                            credentials: ResolvedCredentials::ApiKey(val),
                            source: Source::Env(env_name.to_string()),
                        });
                    }
                }
            }
        }
        if let Some(stored) = self.store.get(provider).cloned() {
            match stored {
                StoredCredential::ApiKey { key } => {
                    return Ok(Resolved {
                        credentials: ResolvedCredentials::ApiKey(key),
                        source: Source::Store,
                    });
                }
                StoredCredential::Aws {
                    access_key_id,
                    secret_access_key,
                    session_token,
                    region,
                } => {
                    return Ok(Resolved {
                        credentials: ResolvedCredentials::Aws(Box::new(AwsCredentials {
                            access_key_id,
                            secret_access_key,
                            session_token,
                            region: region
                                .or_else(|| cloud::default_aws_region())
                                .unwrap_or_else(|| "us-east-1".to_string()),
                        })),
                        source: Source::Store,
                    });
                }
                StoredCredential::OAuth {
                    access_token,
                    refresh_token,
                    expires_at,
                    account_id: _,
                } => {
                    let expired = expires_at > 0 && expires_at <= now_unix() + 30;
                    if !expired {
                        return Ok(Resolved {
                            credentials: ResolvedCredentials::BearerToken(access_token),
                            source: Source::Store,
                        });
                    }
                    if let (Some(rt), Some(cfg)) = (refresh_token, oauth_config(provider)) {
                        let tokens = refresh_oauth(&self.client, &cfg, &rt)
                            .await
                            .map_err(|e| {
                                anyhow!("OAuth token refresh failed:\n{}", error_chain(&e))
                            })?;
                        let mut stored = tokens.clone().into_stored();
                        if let StoredCredential::OAuth {
                            refresh_token: ref mut new_rt,
                            ..
                        } = stored
                        {
                            if new_rt.is_none() {
                                *new_rt = Some(rt);
                            }
                        }
                        self.store.set(provider, stored);
                        self.store_dirty = true;
                        if let Some(StoredCredential::OAuth { access_token, .. }) =
                            self.store.get(provider)
                        {
                            return Ok(Resolved {
                                credentials: ResolvedCredentials::BearerToken(
                                    access_token.clone(),
                                ),
                                source: Source::Store,
                            });
                        }
                    }
                    return Err(anyhow!(
                        "stored OAuth token for {provider} is expired and could not be refreshed; run `oah auth login {provider}`"
                    ));
                }
            }
        }
        // Provider-specific mechanisms.
        match provider {
            "bedrock" => {
                let creds = cloud::aws_credential_chain().await?;
                return Ok(Resolved {
                    credentials: ResolvedCredentials::Aws(Box::new(creds)),
                    source: Source::AwsChain,
                });
            }
            "azure" => {
                if let Some(token) = cloud::azure_entra_token(&self.client).await? {
                    return Ok(Resolved {
                        credentials: ResolvedCredentials::BearerToken(token),
                        source: Source::AzureEntra,
                    });
                }
            }
            "gemini" | "google" => {
                if let Some(token) = cloud::google_adc_token(&self.client).await? {
                    return Ok(Resolved {
                        credentials: ResolvedCredentials::BearerToken(token),
                        source: Source::GoogleAdc,
                    });
                }
            }
            "ollama" => {
                return Ok(Resolved {
                    credentials: ResolvedCredentials::None,
                    source: Source::None,
                });
            }
            _ => {}
        }
        Err(anyhow!(
            "no credential found for provider '{provider}'. Set its API key environment variable, or run `oah auth login {provider}` / `oah auth set-key {provider}`. See docs/AUTH.md."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let (_, challenge) = pkce_challenge(verifier);
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn error_chain_renders_all_causes() {
        let err = anyhow!("inner transport problem")
            .context("middle layer")
            .context("top context");
        let rendered = error_chain(&err);
        assert!(rendered.contains("top context"), "rendered: {rendered}");
        assert!(rendered.contains("middle layer"), "rendered: {rendered}");
        assert!(
            rendered.contains("inner transport problem"),
            "rendered: {rendered}"
        );
    }

    #[test]
    fn authorize_url_contains_pkce_params() {
        let cfg = oauth_config("openai-codex").unwrap();
        let url = build_authorize_url(&cfg, "CHALLENGE", "STATE");
        assert!(url.starts_with("https://auth.openai.com/oauth/authorize?"));
        assert!(url.contains("code_challenge=CHALLENGE"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("response_type=code"));
    }

    #[test]
    fn store_roundtrip_and_perms() {
        let dir = std::env::temp_dir().join(format!("oah-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        let mut store = CredentialStore::default();
        store.set(
            "anthropic",
            StoredCredential::ApiKey {
                key: "sk-test-fake".into(),
            },
        );
        store.save_to(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "auth store must be 0600");
        }
        let loaded = CredentialStore::load_from(&path).unwrap();
        match loaded.get("anthropic") {
            Some(StoredCredential::ApiKey { key }) => assert_eq!(key, "sk-test-fake"),
            _ => panic!("expected stored api key"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
