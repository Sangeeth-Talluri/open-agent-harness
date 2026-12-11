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
            "gemini-4-hydrogen",
            "gemini-4-neon",
            "gemini-4-carbon",
            "gemini-3.8-flash",
            "gemini-3.5-flash-lite",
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
        models: &[
            "mistral-large-latest",
            "mistral-medium-latest",
            "codestral-latest",
            "devstral-latest",
        ],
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
        // Free tier (no card): the models below, each 30 RPM /
        // 1,000 RPD / 8K TPM / 200K TPD as of 2026-12. Llama
        // models left the free tier in 2026-08. See
        // docs/FREE-PROVIDERS.md.
        id: "groq",
        display: "Groq",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://api.groq.com/openai/v1",
        api_key_envs: &["GROQ_API_KEY"],
        family: "other",
        models: &["openai/gpt-oss-120b", "openai/gpt-oss-20b", "qwen/qwen3.8-27b"],
        oauth: false,
    },
    ProviderSpec {
        // $5 trial credit (card required, 30-day expiry) as of
        // 2026-12 — a trial, not a standing free tier. See
        // docs/FREE-PROVIDERS.md.
        id: "cerebras",
        display: "Cerebras",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://api.cerebras.ai/v1",
        api_key_envs: &["CEREBRAS_API_KEY"],
        family: "other",
        models: &["gpt-oss-120b", "qwen-3.8-27b"],
        oauth: false,
    },
    ProviderSpec {
        // Free tier (no card, preview/eval terms): 20 RPM /
        // 20 RPD / 200K TPD per model as of 2026-12. See
        // docs/FREE-PROVIDERS.md.
        id: "sambanova",
        display: "SambaNova",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://api.sambanova.ai/v1",
        api_key_envs: &["SAMBANOVA_API_KEY"],
        family: "other",
        models: &["gpt-oss-120b", "gemma-4-31b-it"],
        oauth: false,
    },
    ProviderSpec {
        // Developer-program access (~40 RPM) is for prototyping,
        // not production, as of 2026-12. See
        // docs/FREE-PROVIDERS.md.
        id: "nvidia",
        display: "NVIDIA NIM",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://integrate.api.nvidia.com/v1",
        api_key_envs: &["NVIDIA_API_KEY"],
        family: "nvidia",
        models: &["nvidia/nemotron-3-ultra-550b-a55b"],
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
        // `:free` models and the `openrouter/free` router cost $0
        // within the free allowance (20 RPM, 50 RPD; 1,000 RPD
        // after $10 lifetime credits) as of 2026-12; free
        // providers may log prompts. See docs/FREE-PROVIDERS.md.
        id: "openrouter",
        display: "OpenRouter",
        kind: ProviderKind::OpenAiChat,
        default_base_url: "https://openrouter.ai/api/v1",
        api_key_envs: &["OPENROUTER_API_KEY"],
        family: "other",
        models: &[
            "openrouter/free",
            "nvidia/nemotron-3-ultra-550b-a55b:free",
            "google/gemma-4-31b-it:free",
            "anthropic/claude-sonnet-4.5",
            "openai/gpt-5",
            "google/gemini-4-neon",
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

/// Model family for a (provider, model) pair. Bedrock, OpenRouter,
/// and the multi-vendor inference hosts (Groq, Cerebras, SambaNova,
/// NVIDIA NIM, Together, Fireworks) serve other vendors' models, so
/// the family follows the *model* there; everywhere else it follows
/// the provider.
pub fn model_family(provider: &str, model: &str) -> String {
    let m = model.to_ascii_lowercase();
    let by_model = if m.contains("claude") {
        Some("anthropic")
    } else if m.contains("gpt-") || m.contains("codex") || m.starts_with("o3") || m.starts_with("o4") {
        Some("openai")
    } else if m.contains("gemini") || m.contains("gemma") {
        Some("google")
    } else if m.contains("llama") || m.contains("meta.") {
        Some("meta")
    } else if m.contains("mistral") || m.contains("codestral") || m.contains("devstral") {
        Some("mistral")
    } else if m.contains("nemotron") {
        Some("nvidia")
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
        "bedrock" | "openrouter" | "together" | "fireworks" | "groq" | "cerebras"
        | "sambanova" | "nvidia" | "custom" | "ollama" => {
            by_model.map(|s| s.to_string()).unwrap_or_else(|| "other".to_string())
        }
        _ => spec(provider)
            .map(|s| s.family.to_string())
            .unwrap_or_else(|| by_model.unwrap_or("other").to_string()),
    }
}

/// One spelling for the same model across providers, for metering
/// and aggregation: the same model reaches the harness under many
/// ids — a router path (`anthropic/claude-sonnet-4-5`), a vendor
/// prefix (`anthropic.claude-sonnet-4-5`), a dated snapshot
/// (`claude-sonnet-4-5-20250929`), a free-route suffix
/// (`...:free`), a versioned deployment suffix (`...-v1:0`).
/// This strips exactly those wrappers and lowercases, so
/// per-request cost can be summed by model instead of by spelling.
///
/// Deliberately narrow: it never invents equivalence beyond
/// spelling. `claude-sonnet-4.5` and `claude-sonnet-4-5` stay
/// distinct, and an unrecognised id passes through lowercased —
/// a wrong merge would corrupt the cost record it feeds.
pub fn canonical_model_name(model: &str) -> String {
    let mut m = model.trim().to_ascii_lowercase();
    // Router-style ids carry the vendor in the path; the model is
    // the final segment.
    if let Some(idx) = m.rfind('/') {
        m = m[idx + 1..].to_string();
    }
    for prefix in ["anthropic.", "meta.", "mistral."] {
        if let Some(rest) = m.strip_prefix(prefix) {
            m = rest.to_string();
            break;
        }
    }
    if let Some(rest) = m.strip_suffix(":free") {
        m = rest.to_string();
    }
    // Versioned deployment suffix: `-v<digits>:<digits>`.
    if let Some(idx) = m.rfind("-v") {
        let tail = &m[idx + 2..];
        if let Some((v, rev)) = tail.split_once(':') {
            if !v.is_empty()
                && v.bytes().all(|b| b.is_ascii_digit())
                && !rev.is_empty()
                && rev.bytes().all(|b| b.is_ascii_digit())
            {
                m.truncate(idx);
            }
        }
    }
    // Dated snapshot suffixes: `-YYYYMMDD` and `-YYYY-MM-DD`.
    let bytes = m.as_bytes();
    let digits = |s: &[u8]| s.iter().all(|b| b.is_ascii_digit());
    if m.len() > 9 && bytes[m.len() - 9] == b'-' && digits(&bytes[m.len() - 8..]) {
        m.truncate(m.len() - 9);
    } else if m.len() > 11
        && bytes[m.len() - 11] == b'-'
        && bytes[m.len() - 6] == b'-'
        && bytes[m.len() - 3] == b'-'
        && digits(&bytes[m.len() - 10..m.len() - 6])
        && digits(&bytes[m.len() - 5..m.len() - 3])
        && digits(&bytes[m.len() - 2..])
    {
        m.truncate(m.len() - 11);
    }
    m
}

/// Capability tier of a model, used ONLY by the model router
/// (`router.rs`) to judge class fit. Ordered weakest → strongest so
/// `rank()` and derived comparisons agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CapabilityTier {
    Fast,
    Standard,
    Strong,
    Frontier,
}

impl CapabilityTier {
    pub fn rank(self) -> u8 {
        match self {
            CapabilityTier::Fast => 1,
            CapabilityTier::Standard => 2,
            CapabilityTier::Strong => 3,
            CapabilityTier::Frontier => 4,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            CapabilityTier::Fast => "fast",
            CapabilityTier::Standard => "standard",
            CapabilityTier::Strong => "strong",
            CapabilityTier::Frontier => "frontier",
        }
    }
}

/// Curated capability metadata for one model: its tier and, when the
/// catalogue can honestly state one, its context window in tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelCaps {
    pub tier: CapabilityTier,
    pub context_window: Option<u64>,
}

/// Curated capability metadata for models in this catalogue.
///
/// Deliberately conservative: tiers are assigned ONLY to models the
/// catalogue already lists (see the provider tables above and
/// `pricing.rs`), and context windows only where the vendor's
/// standard figure is well established. A model with no entry here
/// returns `None` — "unknown fit" — and the router must never rank
/// it above a known-fit model on fit. Local (Ollama) models get a
/// tier by name but NO window: the harness cannot know what the
/// user's local server actually serves, so the window stays unknown
/// rather than guessed.
pub fn model_caps(provider: &str, model: &str) -> Option<ModelCaps> {
    use CapabilityTier::*;
    let mut m = model.to_lowercase();
    // Router-style ids carry the vendor in the path
    // ("anthropic/claude-sonnet-4.5", "accounts/fireworks/models/…");
    // match on the final segment.
    if let Some(idx) = m.rfind('/') {
        m = m[idx + 1..].to_string();
    }
    // Bedrock-style vendor prefixes ("anthropic.claude-…").
    for prefix in ["anthropic.", "meta.", "mistral."] {
        if let Some(rest) = m.strip_prefix(prefix) {
            m = rest.to_string();
            break;
        }
    }
    let m = m.as_str();
    let (tier, window) = if m.contains("claude-opus") {
        (Frontier, Some(200_000))
    } else if m.contains("claude-sonnet") {
        (Strong, Some(200_000))
    } else if m.contains("claude-haiku") {
        (Fast, Some(200_000))
    } else if m.contains("gpt-5") && m.contains("codex") {
        (Strong, Some(400_000))
    } else if m.contains("gpt-5-mini") {
        (Standard, Some(400_000))
    } else if m.contains("gpt-5") {
        (Frontier, Some(400_000))
    } else if m.contains("gpt-4.1") {
        (Strong, Some(1_000_000))
    } else if m.contains("gemini-4-carbon") || m.contains("gemini-4-neon") {
        // Gemini 4 frontier tiers; unified 1,048,576-token window.
        (Frontier, Some(1_048_576))
    } else if m.contains("gemini-4-hydrogen") {
        (Standard, Some(1_048_576))
    } else if m.contains("gemini") && m.contains("flash-lite") {
        (Fast, Some(1_000_000))
    } else if m.contains("gemini") && m.contains("flash") {
        (Standard, Some(1_000_000))
    } else if m.contains("gemini") && m.contains("pro") {
        (Frontier, Some(1_000_000))
    } else if m.contains("mistral-large") {
        (Strong, Some(128_000))
    } else if m.contains("mistral-medium") {
        (Standard, Some(128_000))
    } else if m.contains("codestral") {
        (Standard, Some(256_000))
    } else if m.contains("command-a") {
        (Strong, Some(256_000))
    } else if m.contains("command-r") {
        // command-r and command-r-plus.
        (Standard, Some(128_000))
    } else if m.contains("grok-4") {
        (Frontier, Some(256_000))
    } else if m.contains("grok-3-mini") {
        (Fast, Some(131_072))
    } else if m.contains("grok-3") {
        (Strong, Some(131_072))
    } else if m.contains("deepseek-reasoner") || m.contains("deepseek-r1") {
        (Strong, Some(128_000))
    } else if m.contains("deepseek-chat") {
        (Standard, Some(128_000))
    } else if m.contains("llama-3.1-8b") || m.contains("llama-3p1-8b") {
        (Fast, Some(128_000))
    } else if m.contains("llama") {
        // The catalogue's remaining Llama entries are 70B-class.
        (Standard, Some(128_000))
    } else if m.contains("qwen") && m.contains("coder") {
        (Standard, Some(256_000))
    } else if m.contains("gpt-oss-120b") {
        // Free-tier open-weight models (Groq/Cerebras/SambaNova):
        // conservative tier, window not catalogued — the serving
        // host's limit, not the model's, is what binds there.
        (Standard, None)
    } else if m.contains("gpt-oss-20b") {
        (Fast, None)
    } else if m.contains("qwen") {
        (Standard, None)
    } else if m.contains("nemotron") && m.contains("ultra") {
        (Strong, None)
    } else if m.contains("gemma") {
        (Standard, None)
    } else if m.contains("devstral") {
        (Standard, None)
    } else if m.contains("sonar-pro") {
        (Standard, Some(200_000))
    } else if m.contains("sonar") {
        (Fast, Some(128_000))
    } else {
        return None;
    };
    // A local server's real window is the user's configuration, not
    // the catalogue's business: keep the tier, drop the window.
    let context_window = if provider == "ollama" { None } else { window };
    Some(ModelCaps { tier, context_window })
}

/// The thinking level to actually send for a model, given the
/// level the router asked for — or `None` when the model does not
/// take a thinking level and the field must be omitted.
///
/// Only the Gemini 4 family is catalogued as supporting it
/// (verified 2026-12-10): Hydrogen and Neon accept
/// low/medium/high/xhigh (Hydrogen defaults to `high` when the
/// field is absent — the expensive silent default this exists to
/// override); Carbon caps at `high`, so `xhigh` clamps down.
/// Anything else returns `None` rather than guessing at an API
/// field the catalogue cannot vouch for.
pub fn thinking_level_for_model(model: &str, requested: &str) -> Option<&'static str> {
    let m = model.to_ascii_lowercase();
    let level = match requested {
        "low" => "low",
        "medium" => "medium",
        "high" => "high",
        "xhigh" => "xhigh",
        _ => return None,
    };
    if m.contains("gemini-4-hydrogen") || m.contains("gemini-4-neon") {
        Some(level)
    } else if m.contains("gemini-4-carbon") {
        Some(if level == "xhigh" { "high" } else { level })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_covers_all_major_providers() {
        for id in [
            "anthropic", "openai", "gemini", "bedrock", "azure", "mistral", "cohere", "xai",
            "deepseek", "groq", "cerebras", "sambanova", "nvidia", "together", "fireworks",
            "openrouter", "perplexity", "ollama", "custom",
        ] {
            assert!(spec(id).is_some(), "missing provider {id}");
        }
    }

    #[test]
    fn family_follows_model_on_routers() {
        assert_eq!(model_family("bedrock", "anthropic.claude-sonnet-4-5"), "anthropic");
        assert_eq!(model_family("openrouter", "openai/gpt-5"), "openai");
        // Multi-vendor free-tier hosts: family follows the model,
        // so a gpt-oss worker and a qwen critic stay cross-family.
        assert_eq!(model_family("groq", "openai/gpt-oss-120b"), "openai");
        assert_eq!(model_family("groq", "qwen/qwen3.8-27b"), "alibaba");
        assert_eq!(model_family("cerebras", "gpt-oss-120b"), "openai");
        assert_eq!(model_family("cerebras", "qwen-3.8-27b"), "alibaba");
        assert_eq!(model_family("sambanova", "gemma-4-31b-it"), "google");
        assert_eq!(model_family("nvidia", "nvidia/nemotron-3-ultra-550b-a55b"), "nvidia");
        assert_eq!(
            model_family("openrouter", "nvidia/nemotron-3-ultra-550b-a55b:free"),
            "nvidia"
        );
        assert_eq!(model_family("openrouter", "google/gemma-4-31b-it:free"), "google");
        assert_eq!(model_family("anthropic", "claude-sonnet-4-5"), "anthropic");
        assert_eq!(model_family("openai", "gpt-5"), "openai");
    }

    #[test]
    fn canonical_model_name_unifies_spellings_not_models() {
        // Same model, many provider spellings -> one name.
        for spelling in [
            "claude-sonnet-4-5",
            "anthropic/claude-sonnet-4-5",
            "anthropic.claude-sonnet-4-5",
            "Claude-Sonnet-4-5-20250929",
            "anthropic.claude-sonnet-4-5-20250929-v1:0",
        ] {
            assert_eq!(canonical_model_name(spelling), "claude-sonnet-4-5", "{spelling}");
        }
        assert_eq!(
            canonical_model_name("nvidia/nemotron-3-ultra-550b-a55b:free"),
            "nemotron-3-ultra-550b-a55b"
        );
        assert_eq!(canonical_model_name("gpt-5-2025-08-07"), "gpt-5");
        // No invented equivalence: dotted and dashed versions stay
        // distinct, unknown ids pass through, a trailing number
        // that is part of the name is not a date.
        assert_eq!(canonical_model_name("claude-sonnet-4.5"), "claude-sonnet-4.5");
        assert_eq!(canonical_model_name("some-local-model"), "some-local-model");
        assert_eq!(canonical_model_name("llama-3.1-8b"), "llama-3.1-8b");
    }

    #[test]
    fn caps_cover_catalogue_models_conservatively() {
        use CapabilityTier::*;
        let caps = |p: &str, m: &str| model_caps(p, m).map(|c| (c.tier, c.context_window));
        assert_eq!(caps("anthropic", "claude-opus-4-5"), Some((Frontier, Some(200_000))));
        assert_eq!(caps("anthropic", "claude-sonnet-4-5"), Some((Strong, Some(200_000))));
        assert_eq!(caps("anthropic", "claude-haiku-4-5"), Some((Fast, Some(200_000))));
        assert_eq!(caps("openai", "gpt-5.1-codex"), Some((Strong, Some(400_000))));
        assert_eq!(caps("openai", "gpt-5"), Some((Frontier, Some(400_000))));
        assert_eq!(caps("openai", "gpt-5-mini"), Some((Standard, Some(400_000))));
        assert_eq!(caps("google", "gemini-2.5-pro"), Some((Frontier, Some(1_000_000))));
        assert_eq!(caps("google", "gemini-2.5-flash"), Some((Standard, Some(1_000_000))));
        assert_eq!(caps("google", "gemini-2.5-flash-lite"), Some((Fast, Some(1_000_000))));
        // Gemini 4 family (Nov 2026) + current Flash tiers.
        assert_eq!(caps("gemini", "gemini-4-carbon"), Some((Frontier, Some(1_048_576))));
        assert_eq!(caps("gemini", "gemini-4-neon"), Some((Frontier, Some(1_048_576))));
        assert_eq!(caps("gemini", "gemini-4-hydrogen"), Some((Standard, Some(1_048_576))));
        assert_eq!(caps("gemini", "gemini-3.8-flash"), Some((Standard, Some(1_000_000))));
        assert_eq!(caps("gemini", "gemini-3.5-flash-lite"), Some((Fast, Some(1_000_000))));
        assert_eq!(caps("xai", "grok-3-mini"), Some((Fast, Some(131_072))));
        assert_eq!(caps("deepseek", "deepseek-reasoner"), Some((Strong, Some(128_000))));
        // Router-style and Bedrock-style ids normalize to the model.
        assert_eq!(caps("openrouter", "anthropic/claude-sonnet-4.5"), Some((Strong, Some(200_000))));
        assert_eq!(
            caps("bedrock", "anthropic.claude-sonnet-4-5-v1:0"),
            Some((Strong, Some(200_000)))
        );
        // Free-tier open-weight models: conservative tier, window
        // honestly uncatalogued (the host's allowance binds first).
        assert_eq!(caps("groq", "openai/gpt-oss-120b"), Some((Standard, None)));
        assert_eq!(caps("groq", "openai/gpt-oss-20b"), Some((Fast, None)));
        assert_eq!(caps("groq", "qwen/qwen3.8-27b"), Some((Standard, None)));
        assert_eq!(caps("cerebras", "qwen-3.8-27b"), Some((Standard, None)));
        assert_eq!(caps("sambanova", "gemma-4-31b-it"), Some((Standard, None)));
        assert_eq!(
            caps("openrouter", "nvidia/nemotron-3-ultra-550b-a55b:free"),
            Some((Strong, None))
        );
        assert_eq!(caps("openrouter", "google/gemma-4-31b-it:free"), Some((Standard, None)));
        assert_eq!(caps("mistral", "devstral-latest"), Some((Standard, None)));
        // The free router picks its own model: fit stays unknown.
        assert_eq!(model_caps("openrouter", "openrouter/free"), None);
        // Local models: tier by name, window honestly unknown.
        assert_eq!(caps("ollama", "llama3.3"), Some((Standard, None)));
        // Models outside the catalogue: no invented metadata.
        assert_eq!(model_caps("custom", "muse-spark-1.3"), None);
        assert_eq!(model_caps("fake", "fake-1"), None);
    }

    #[test]
    fn thinking_level_only_for_gemini_4_with_carbon_clamp() {
        assert_eq!(thinking_level_for_model("gemini-4-hydrogen", "low"), Some("low"));
        assert_eq!(thinking_level_for_model("gemini-4-neon", "xhigh"), Some("xhigh"));
        // Carbon caps at high.
        assert_eq!(thinking_level_for_model("gemini-4-carbon", "xhigh"), Some("high"));
        assert_eq!(thinking_level_for_model("gemini-4-carbon", "medium"), Some("medium"));
        // Not catalogued as supporting it: omit the field.
        assert_eq!(thinking_level_for_model("gemini-3.5-flash-lite", "low"), None);
        assert_eq!(thinking_level_for_model("claude-sonnet-4-5", "low"), None);
        assert_eq!(thinking_level_for_model("gemini-4-neon", "turbo"), None);
    }
}
