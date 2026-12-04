//! The unified provider trait and the factory that builds a provider
//! from configuration + resolved credentials.

use anyhow::{anyhow, Result};
use async_trait::async_trait;

use crate::auth::{Resolved, ResolvedCredentials};
use crate::spec::{spec, ProviderKind};
use crate::types::{ChatRequest, ChatResponse, StreamEvent, StreamSink};

#[async_trait]
pub trait Provider: Send + Sync {
    /// Provider id, e.g. "anthropic".
    fn id(&self) -> &str;

    /// One chat completion (non-streaming).
    async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse>;

    /// Streaming chat. The default implementation calls `chat` and
    /// emits the full text as a single delta — providers override it
    /// when their API supports real token streaming. The fallback is
    /// a documented behaviour, not a silent degradation: callers can
    /// check `supports_streaming`.
    async fn chat_stream(
        &self,
        req: &ChatRequest,
        sink: &mut dyn StreamSink,
    ) -> Result<ChatResponse> {
        let resp = self.chat(req).await?;
        let text = resp.message.text();
        if !text.is_empty() {
            sink.on_event(StreamEvent::TextDelta(text)).await;
        }
        for (id, name, _) in resp.message.tool_uses() {
            sink.on_event(StreamEvent::ToolUseStart { id, name }).await;
        }
        Ok(resp)
    }

    fn supports_streaming(&self) -> bool {
        false
    }
}

/// Everything needed to construct a provider.
#[derive(Debug, Clone, Default)]
pub struct ProviderConfig {
    pub base_url: Option<String>,
    /// Azure OpenAI: deployment name (used as the model path segment).
    pub azure_deployment: Option<String>,
    pub azure_api_version: String,
    /// AWS region for Bedrock.
    pub aws_region: Option<String>,
    /// Extra static headers (e.g. chatgpt-account-id for Codex OAuth).
    pub extra_headers: Vec<(String, String)>,
    /// Prompt caching where the API needs explicit breakpoints
    /// (Anthropic). `None` = the provider default (on).
    pub prompt_cache: Option<bool>,
}

impl ProviderConfig {
    pub fn new() -> Self {
        ProviderConfig {
            azure_api_version: "2024-10-21".to_string(),
            ..Default::default()
        }
    }
}

/// Build a provider by id. `resolved` carries the credentials from
/// the auth resolution chain.
pub fn build_provider(
    provider_id: &str,
    cfg: &ProviderConfig,
    resolved: &Resolved,
) -> Result<Box<dyn Provider>> {
    if provider_id == "fake" {
        return Ok(Box::new(crate::providers::fake::FakeProvider::new(
            Vec::new(),
        )));
    }
    let spec = spec(provider_id).ok_or_else(|| anyhow!("unknown provider '{provider_id}'"))?;
    let base_url = cfg
        .base_url
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| spec.default_base_url.to_string());
    let client = crate::http::client();
    match spec.kind {
        ProviderKind::Anthropic => Ok(Box::new(crate::providers::anthropic::AnthropicProvider {
            id: provider_id.to_string(),
            client,
            base_url,
            credentials: resolved.credentials.clone(),
            prompt_cache: cfg.prompt_cache.unwrap_or(true),
        })),
        ProviderKind::OpenAiChat => Ok(Box::new(crate::providers::openai::OpenAiProvider {
            id: provider_id.to_string(),
            client,
            base_url,
            credentials: resolved.credentials.clone(),
            responses: false,
            azure: if provider_id == "azure" {
                Some(crate::providers::openai::AzureConfig {
                    deployment: cfg.azure_deployment.clone(),
                    api_version: cfg.azure_api_version.clone(),
                })
            } else {
                None
            },
            extra_headers: cfg.extra_headers.clone(),
        })),
        ProviderKind::OpenAiResponses => {
            Ok(Box::new(crate::providers::openai::OpenAiProvider {
                id: provider_id.to_string(),
                client,
                base_url,
                credentials: resolved.credentials.clone(),
                responses: true,
                azure: None,
                extra_headers: cfg.extra_headers.clone(),
            }))
        }
        ProviderKind::Gemini => Ok(Box::new(crate::providers::gemini::GeminiProvider {
            id: provider_id.to_string(),
            client,
            base_url,
            credentials: resolved.credentials.clone(),
        })),
        ProviderKind::Cohere => Ok(Box::new(crate::providers::cohere::CohereProvider {
            id: provider_id.to_string(),
            client,
            base_url,
            credentials: resolved.credentials.clone(),
        })),
        ProviderKind::Bedrock => {
            let region = cfg
                .aws_region
                .clone()
                .or_else(crate::cloud::default_aws_region)
                .unwrap_or_else(|| "us-east-1".to_string());
            let base_url = if base_url.is_empty() {
                format!("https://bedrock-runtime.{region}.amazonaws.com")
            } else {
                base_url
            };
            Ok(Box::new(crate::providers::bedrock::BedrockProvider {
                id: provider_id.to_string(),
                client,
                base_url,
                region,
                credentials: resolved.credentials.clone(),
            }))
        }
    }
}

/// Apply the standard credential headers for OpenAI-style APIs.
pub fn apply_bearer(
    builder: reqwest::RequestBuilder,
    credentials: &ResolvedCredentials,
) -> reqwest::RequestBuilder {
    match credentials {
        ResolvedCredentials::ApiKey(key) | ResolvedCredentials::BearerToken(key) => {
            builder.bearer_auth(key)
        }
        _ => builder,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Resolved, ResolvedCredentials, Source};

    #[test]
    fn factory_builds_every_catalogue_provider() {
        let resolved = Resolved {
            credentials: ResolvedCredentials::ApiKey("sk-fake".into()),
            source: Source::Env("TEST".into()),
        };
        let cfg = ProviderConfig::new();
        for spec in crate::spec::PROVIDERS {
            if spec.id == "bedrock" {
                continue; // needs AWS creds variant; built in its own test
            }
            let p = build_provider(spec.id, &cfg, &resolved);
            assert!(p.is_ok(), "provider {} failed to build", spec.id);
        }
        let aws = Resolved {
            credentials: ResolvedCredentials::Aws(Box::new(crate::cloud::AwsCredentials {
                access_key_id: "AKIAFAKE".into(),
                secret_access_key: "fake".into(),
                session_token: None,
                region: "us-east-1".into(),
            })),
            source: Source::AwsChain,
        };
        assert!(build_provider("bedrock", &cfg, &aws).is_ok());
    }

    #[test]
    fn unknown_provider_errors() {
        let resolved = Resolved {
            credentials: ResolvedCredentials::None,
            source: Source::None,
        };
        assert!(build_provider("nope", &ProviderConfig::new(), &resolved).is_err());
    }
}
