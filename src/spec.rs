//! The provider catalogue: every provider the harness knows about,
//! how to reach it, which environment variables carry its key, which
//! model family it belongs to (used by the cross-family critic rule),
//! and a few well-known models for `oah models`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// Anthropic Messages API.
    Anthropic,
    /// OpenAI Chat Completions wire format (also used by every
    /// OpenAI-compatible endpoint).
    OpenAiChat,
    /// OpenAI Responses API wire format.
    OpenAiResponses,
    /// Google Gemini generateContent API.
    Gemini,
    /// Cohere v2 chat API.
    Cohere,
    /// AWS Bedrock Converse API (SigV4 signed).
    Bedrock,
}

#[derive(Debug, Clone)]
pub struct ProviderSpec {
    pub id: &'static str,
    pub display: &'static str,
    pub kind: ProviderKind,
    pub default_base_url: &'static str,
    /// Environment variables that may carry the API key, in order.
    pub api_key_envs: &'static [&'static str],
    /// Model family for the critic invariant.
    pub family: &'static str,
    pub models: &'static [&'static str],
    /// Supports OAuth login (`oah auth login <id>`).
    pub oauth: bool,
}

pub const PROVIDERS: &[ProviderSpec] = &[
    ProviderSpec {
        id: "anthropic",
        display: "Anthropic",
        kind: ProviderKind::Anthropic,
        default_base_url: "https://api.anthropic.com",
        api_key_envs: &["ANTHROPIC_API_KEY"],
        family: "anthropic",
        models: &[
            "claude-sonnet-4-5",
            "claude-opus-4-5",
            "claude-haiku-4-5",
        ],
        oauth: true,
    },
    ProviderSpec {
        id: "openai",
        display: "OpenAI",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://api.openai.com/v1",
        api_key_envs: &["OPENAI_API_KEY"],
        family: "openai",
        models: &["gpt-5.1", "gpt-5", "gpt-5-mini", "gpt-4.1"],
        oauth: false,
    },
    ProviderSpec {
        id: "openai-responses",
        display: "OpenAI (Responses API)",
        kind: ProviderKind::OpenAiResponses,
        default_base_url: "https://api.openai.com/v1",
        api_key_envs: &["OPENAI_API_KEY"],
        family: "openai",
        models: &["gpt-5.1", "gpt-5", "gpt-5-mini"],
        oauth: false,
    },
    ProviderSpec {
        id: "openai-codex",
        display: "OpenAI Codex (ChatGPT OAuth)",
        kind: ProviderKind::OpenAiResponses,
        default_base_url: "https://chatgpt.com/backend-api/codex",
        api_key_envs: &[],
        family: "openai",
        models: &["gpt-5.1-codex", "gpt-5-codex"],
        oauth: true,
    },
    ProviderSpec {
        id: "gemini",
        display: "Google Gemini",
        kind: ProviderKind::Gemini,
        default_base_url: "https://generativelanguage.googleapis.com",
        api_key_envs: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        family: "google",
        models: &[
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "gemini-2.5-flash-lite",
        ],
        oauth: true,
    },
    ProviderSpec {
        id: "bedrock",
        display: "AWS Bedrock",
        kind: ProviderKind::Bedrock,
        default_base_url: "",
        api_key_envs: &["AWS_BEARER_TOKEN_BEDROCK"],
        family: "aws",
        models: &[
            "anthropic.claude-sonnet-4-5-20250929-v1:0",
            "anthropic.claude-opus-4-5-20251101-v1:0",
            "meta.llama3-3-70b-instruct-v1:0",
        ],
        oauth: false,
    },
    ProviderSpec {
        id: "azure",
        display: "Azure OpenAI",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "",
        api_key_envs: &["AZURE_OPENAI_API_KEY"],
        family: "openai",
        models: &["gpt-5", "gpt-4.1"],
        oauth: false,
    },
    ProviderSpec {
        id: "mistral",
        display: "Mistral AI",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://api.mistral.ai/v1",
        api_key_envs: &["MISTRAL_API_KEY"],
        family: "mistral",
        models: &["mistral-large-latest", "mistral-medium-latest", "codestral-latest"],
        oauth: false,
    },
    ProviderSpec {
        id: "cohere",
        display: "Cohere",
        kind: ProviderKind::Cohere,
        default_base_url: "https://api.cohere.com",
        api_key_envs: &["COHERE_API_KEY"],
        family: "cohere",
        models: &["command-a-03-2025", "command-r-plus", "command-r"],
        oauth: false,
    },
    ProviderSpec {
        id: "xai",
        display: "xAI",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://api.x.ai/v1",
        api_key_envs: &["XAI_API_KEY"],
        family: "xai",
        models: &["grok-4", "grok-3", "grok-3-mini"],
        oauth: false,
    },
    ProviderSpec {
        id: "deepseek",
        display: "DeepSeek",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://api.deepseek.com/v1",
        api_key_envs: &["DEEPSEEK_API_KEY"],
        family: "deepseek",
        models: &["deepseek-chat", "deepseek-reasoner"],
        oauth: false,
    },
    ProviderSpec {
        id: "groq",
        display: "Groq",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://api.groq.com/openai/v1",
        api_key_envs: &["GROQ_API_KEY"],
        family: "meta",
        models: &["llama-3.3-70b-versatile", "llama-3.1-8b-instant"],
        oauth: false,
    },
    ProviderSpec {
        id: "together",
        display: "Together AI",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://api.together.xyz/v1",
        api_key_envs: &["TOGETHER_API_KEY"],
        family: "other",
        models: &["meta-llama/Llama-3.3-70B-Instruct-Turbo"],
        oauth: false,
    },
    ProviderSpec {
        id: "fireworks",
        display: "Fireworks AI",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://api.fireworks.ai/inference/v1",
        api_key_envs: &["FIREWORKS_API_KEY"],
        family: "other",
        models: &["accounts/fireworks/models/llama-v3p3-70b-instruct"],
        oauth: false,
    },
    ProviderSpec {
        id: "openrouter",
        display: "OpenRouter",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://openrouter.ai/api/v1",
        api_key_envs: &["OPENROUTER_API_KEY"],
        family: "other",
        models: &[
            "anthropic/claude-sonnet-4.5",
            "openai/gpt-5",
            "google/gemini-2.5-pro",
        ],
        oauth: false,
    },
    ProviderSpec {
        id: "perplexity",
        display: "Perplexity",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://api.perplexity.ai",
        api_key_envs: &["PERPLEXITY_API_KEY"],
        family: "perplexity",
        models: &["sonar-pro", "sonar"],
        oauth: false,
    },
    ProviderSpec {
        id: "ollama",
        display: "Ollama (local)",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "http://localhost:11434/v1",
        api_key_envs: &["OLLAMA_API_KEY"],
        family: "local",
        models: &["llama3.3", "qwen3-coder", "deepseek-r1"],
        oauth: false,
    },
    ProviderSpec {
        id: "custom",
        display: "Custom OpenAI-compatible endpoint",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "",
        api_key_envs: &["OAH_CUSTOM_API_KEY"],
        family: "other",
        models: &[],
        oauth: false,
    },
];

pub fn spec(id: &str) -> Option<&'static ProviderSpec> {
    PROVIDERS.iter().find(|p| p.id == id)
}

/// Model family for a (provider, model) pair. Bedrock and OpenRouter
/// route other vendors' models, so the family follows the *model*
/// there; everywhere else it follows the provider.
pub fn model_family(provider: &str, model: &str) -> String {
    let m = model.to_ascii_lowercase();
    let by_model = if m.contains("claude") {
        Some("anthropic")
    } else if m.contains("gpt-") || m.contains("codex") || m.starts_with("o3") || m.starts_with("o4") {
        Some("openai")
    } else if m.contains("gemini") {
        Some("google")
    } else if m.contains("llama") || m.contains("meta.") {
        Some("meta")
    } else if m.contains("mistral") || m.contains("codestral") {
        Some("mistral")
    } else if m.contains("command") {
        Some("cohere")
    } else if m.contains("grok") {
        Some("xai")
    } else if m.contains("deepseek") {
        Some("deepseek")
    } else if m.contains("qwen") {
        Some("alibaba")
    } else {
        None
    };
    match provider {
        "bedrock" | "openrouter" | "together" | "fireworks" | "groq" | "custom" | "ollama" => {
            by_model.map(|s| s.to_string()).unwrap_or_else(|| "other".to_string())
        }
        _ => spec(provider)
            .map(|s| s.family.to_string())
            .unwrap_or_else(|| by_model.unwrap_or("other").to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_covers_all_major_providers() {
        for id in [
            "anthropic", "openai", "gemini", "bedrock", "azure", "mistral", "cohere", "xai",
            "deepseek", "groq", "together", "fireworks", "openrouter", "perplexity", "ollama",
            "custom",
        ] {
            assert!(spec(id).is_some(), "missing provider {id}");
        }
    }

    #[test]
    fn family_follows_model_on_routers() {
        assert_eq!(model_family("bedrock", "anthropic.claude-sonnet-4-5"), "anthropic");
        assert_eq!(model_family("openrouter", "openai/gpt-5"), "openai");
        assert_eq!(model_family("anthropic", "claude-sonnet-4-5"), "anthropic");
        assert_eq!(model_family("openai", "gpt-5"), "openai");
    }
}
