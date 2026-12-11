//! Model pricing table (USD per 1M tokens, input / output).
//!
//! Prices are the providers' published list prices as of 2026-12.
//! Prices change — check the provider's pricing page before budgeting
//! real money. A model that is not in this table has **unknown** cost:
//! the harness reports `None` and never invents a number. Cache reads
//! are billed at the input price unless a cache price is listed.
//!
//! Free-tier entries are the one deliberate $0: models a provider
//! serves at no charge within a rate/day allowance (see
//! `docs/FREE-PROVIDERS.md`). They are labelled `free_tier` so
//! displays can say "free tier" instead of a bare $0, and they are
//! scoped to the exact free models — a paid model on the same
//! provider stays unknown rather than inheriting the $0. Trial
//! credits (e.g. Cerebras) and prototyping access (e.g. NVIDIA
//! NIM) are NOT free tiers and stay unpriced.

use crate::types::Usage;

pub struct Price {
    pub input_per_m: f64,
    pub output_per_m: f64,
    pub cache_read_per_m: Option<f64>,
    /// $0 within a provider free-tier allowance, not a list price.
    pub free_tier: bool,
}

fn p(input: f64, output: f64) -> Price {
    Price {
        input_per_m: input,
        output_per_m: output,
        cache_read_per_m: None,
        free_tier: false,
    }
}

fn pc(input: f64, output: f64, cache_read: f64) -> Price {
    Price {
        input_per_m: input,
        output_per_m: output,
        cache_read_per_m: Some(cache_read),
        free_tier: false,
    }
}

fn free() -> Price {
    Price {
        input_per_m: 0.0,
        output_per_m: 0.0,
        cache_read_per_m: Some(0.0),
        free_tier: true,
    }
}

/// Look up a model's list price by (provider, model). Model matching is
/// by prefix so dated snapshots (e.g. `claude-sonnet-4-5-20250929`)
/// resolve to the family price.
pub fn price_for(provider: &str, model: &str) -> Option<Price> {
    let m = model.to_ascii_lowercase();
    // Bedrock ids look like "anthropic.claude-sonnet-4-5-…" — strip a
    // vendor prefix so the family price still resolves.
    let m = m
        .strip_prefix("anthropic.")
        .or_else(|| m.strip_prefix("meta."))
        .or_else(|| m.strip_prefix("mistral."))
        .unwrap_or(&m)
        .to_string();
    let has = |prefix: &str| m.starts_with(prefix);
    match provider {
        "anthropic" | "bedrock" => {
            if has("claude-opus-4") {
                Some(pc(5.0, 25.0, 0.50))
            } else if has("claude-sonnet-4") {
                Some(pc(3.0, 15.0, 0.30))
            } else if has("claude-haiku-4") {
                Some(pc(1.0, 5.0, 0.10))
            } else if has("claude-3-5-sonnet") {
                Some(pc(3.0, 15.0, 0.30))
            } else if has("claude-3-5-haiku") {
                Some(pc(0.80, 4.0, 0.08))
            } else {
                None
            }
        }
        "openai" | "openai-codex" | "azure" => {
            if has("gpt-5.1") || has("gpt-5") && !has("gpt-5-mini") && !has("gpt-5-nano") {
                Some(pc(1.25, 10.0, 0.125))
            } else if has("gpt-5-mini") {
                Some(pc(0.25, 2.0, 0.025))
            } else if has("gpt-5-nano") {
                Some(pc(0.05, 0.40, 0.005))
            } else if has("gpt-4.1") && !has("gpt-4.1-mini") && !has("gpt-4.1-nano") {
                Some(pc(2.0, 8.0, 0.50))
            } else if has("gpt-4.1-mini") {
                Some(pc(0.40, 1.60, 0.10))
            } else if has("gpt-4o") && !has("gpt-4o-mini") {
                Some(pc(2.50, 10.0, 1.25))
            } else if has("gpt-4o-mini") {
                Some(pc(0.15, 0.60, 0.075))
            } else if has("o3") && !has("o3-mini") {
                Some(pc(2.0, 8.0, 0.50))
            } else if has("o4-mini") || has("o3-mini") {
                Some(pc(1.10, 4.40, 0.275))
            } else {
                None
            }
        }
        "gemini" | "google" => {
            // Gemini 4 family (Nov 2026) + current Flash tiers,
            // verified against Google's pricing page 2026-12-10.
            // Thinking tokens bill at the output rate; cached input
            // is the implicit-cache rate. `gemini-4-argon` is
            // deprecated (auto-routes to Carbon) and deliberately
            // absent — it must never be catalogued or priced.
            if has("gemini-4-carbon") {
                Some(pc(4.0, 20.0, 0.20))
            } else if has("gemini-4-neon") {
                Some(pc(3.0, 15.0, 0.15))
            } else if has("gemini-4-hydrogen") {
                Some(pc(1.50, 7.50, 0.075))
            } else if has("gemini-3.8-flash") {
                // Intro price through 2026-12-31; doubles to
                // $1.50/$7.50 on 2027-01-01 — update this entry
                // then, or it silently under-reports cost.
                Some(p(0.75, 3.75))
            } else if has("gemini-3.5-flash-lite") {
                Some(pc(0.30, 2.50, 0.03))
            } else if has("gemini-2.5-pro") || has("gemini-3-pro") {
                Some(pc(1.25, 10.0, 0.125))
            } else if has("gemini-2.5-flash") || has("gemini-3-flash") {
                Some(pc(0.30, 2.50, 0.03))
            } else if has("gemini-2.5-flash-lite") {
                Some(pc(0.10, 0.40, 0.01))
            } else if has("gemini-2.0-flash") {
                Some(pc(0.10, 0.40, 0.01))
            } else {
                None
            }
        }
        "mistral" => {
            if has("mistral-large") {
                Some(p(2.0, 6.0))
            } else if has("mistral-medium") {
                Some(p(0.40, 2.0))
            } else if has("mistral-small") || has("codestral") {
                Some(p(0.10, 0.30))
            } else {
                None
            }
        }
        "cohere" => {
            if has("command-a") {
                Some(p(2.50, 10.0))
            } else if has("command-r-plus") {
                Some(p(2.50, 10.0))
            } else if has("command-r") {
                Some(p(0.15, 0.60))
            } else {
                None
            }
        }
        "xai" => {
            if has("grok-4") {
                Some(p(3.0, 15.0))
            } else if has("grok-3") && !has("grok-3-mini") {
                Some(p(3.0, 15.0))
            } else if has("grok-3-mini") || has("grok-code") {
                Some(p(0.30, 0.50))
            } else {
                None
            }
        }
        "deepseek" => {
            if has("deepseek-chat") || has("deepseek-reasoner") {
                Some(pc(0.28, 0.42, 0.028))
            } else {
                None
            }
        }
        // Free tiers (2026-12, docs/FREE-PROVIDERS.md): $0 within
        // the provider's allowance, scoped to the catalogued free
        // models only. Anything else on these providers is
        // unknown, never $0 by association.
        "groq" => {
            if m.contains("gpt-oss-120b")
                || m.contains("gpt-oss-20b")
                || m.contains("qwen3.8-27b")
            {
                Some(free())
            } else {
                None
            }
        }
        "sambanova" => {
            if m.contains("gpt-oss-120b") || m.contains("gemma-4-31b") {
                Some(free())
            } else {
                None
            }
        }
        "openrouter" => {
            // `:free` variants and the free router are $0 within
            // the free allowance; paid OpenRouter models stay
            // unknown (their price is the routed provider's).
            if m == "openrouter/free" || m.ends_with(":free") {
                Some(free())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Cost of one call, or `None` when the model price is unknown.
pub fn cost_for(provider: &str, model: &str, usage: &Usage) -> Option<f64> {
    let price = price_for(provider, model)?;
    let cache_read_price = price.cache_read_per_m.unwrap_or(price.input_per_m);
    // Cache-read accounting differs by API: Anthropic/Bedrock report
    // cache reads OUTSIDE input_tokens, while OpenAI-style and
    // Gemini reporting include them INSIDE the prompt token count
    // (Gemini's cachedContentTokenCount is a subset of
    // promptTokenCount). Billing input + cache reads for the
    // inclusive APIs double-charges the cached portion at the full
    // input price, so subtract it there first.
    let cache_included_in_input = matches!(
        provider,
        "openai" | "openai-codex" | "azure" | "gemini" | "google"
    );
    let billed_input = if cache_included_in_input {
        usage.input_tokens.saturating_sub(usage.cache_read_tokens)
    } else {
        usage.input_tokens
    };
    let cost = (billed_input as f64) * price.input_per_m / 1_000_000.0
        + (usage.cache_read_tokens as f64) * cache_read_price / 1_000_000.0
        + (usage.output_tokens as f64) * price.output_per_m / 1_000_000.0;
    Some(cost)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_model_has_price() {
        let mut u = Usage::default();
        u.input_tokens = 1_000_000;
        u.output_tokens = 1_000_000;
        let c = cost_for("anthropic", "claude-sonnet-4-5-20250929", &u).unwrap();
        assert!((c - 18.0).abs() < 1e-9);
    }

    #[test]
    fn gemini_4_and_current_flash_prices_are_pinned() {
        // Verified against Google's pricing page 2026-12-10.
        let pin = |model: &str, input: f64, output: f64, cache: Option<f64>| {
            let p = price_for("gemini", model)
                .unwrap_or_else(|| panic!("{model} must be priced"));
            assert_eq!(p.input_per_m, input, "{model} input");
            assert_eq!(p.output_per_m, output, "{model} output");
            assert_eq!(p.cache_read_per_m, cache, "{model} cache");
        };
        pin("gemini-4-carbon", 4.0, 20.0, Some(0.20));
        pin("gemini-4-neon", 3.0, 15.0, Some(0.15));
        pin("gemini-4-hydrogen", 1.50, 7.50, Some(0.075));
        // Intro price through 2026-12-31 (doubles 2027-01-01).
        pin("gemini-3.8-flash", 0.75, 3.75, None);
        // The model live-tested 2026-12-09: previously matched no
        // prefix and reported cost "unknown".
        pin("gemini-3.5-flash-lite", 0.30, 2.50, Some(0.03));
        // Deprecated and auto-routed: never catalogued or priced.
        assert!(price_for("gemini", "gemini-4-argon").is_none());
    }

    #[test]
    fn gemini_cache_reads_are_not_double_billed() {
        // Gemini reports cachedContentTokenCount INSIDE
        // promptTokenCount: 1M prompt tokens of which 800k were
        // cache reads on flash-lite ($0.30 in / $0.03 cached)
        // costs 200k*$0.30 + 800k*$0.03 = $0.084, not $0.324.
        let mut u = Usage::default();
        u.input_tokens = 1_000_000;
        u.cache_read_tokens = 800_000;
        let c = cost_for("gemini", "gemini-3.5-flash-lite", &u).unwrap();
        assert!((c - 0.084).abs() < 1e-9, "cost was {c}");
        // Anthropic reports cache reads outside input_tokens:
        // both are billed, nothing subtracted.
        let c = cost_for("anthropic", "claude-sonnet-4-5", &u).unwrap();
        assert!((c - (3.0 + 0.8 * 0.30)).abs() < 1e-9, "cost was {c}");
    }

    #[test]
    fn free_tier_models_are_zero_and_labelled() {
        let mut u = Usage::default();
        u.input_tokens = 1_000_000;
        u.output_tokens = 1_000_000;
        for (provider, model) in [
            ("groq", "openai/gpt-oss-120b"),
            ("groq", "openai/gpt-oss-20b"),
            ("groq", "qwen/qwen3.8-27b"),
            ("sambanova", "gpt-oss-120b"),
            ("sambanova", "gemma-4-31b-it"),
            ("openrouter", "openrouter/free"),
            ("openrouter", "nvidia/nemotron-3-ultra-550b-a55b:free"),
            ("openrouter", "google/gemma-4-31b-it:free"),
        ] {
            let price = price_for(provider, model)
                .unwrap_or_else(|| panic!("{provider}/{model} must be priced"));
            assert!(price.free_tier, "{provider}/{model} must be labelled free-tier");
            assert_eq!(cost_for(provider, model, &u), Some(0.0));
        }
        // The $0 never leaks to paid models on the same provider,
        // and trial/prototyping access is not a free tier.
        assert!(price_for("groq", "llama-3.3-70b-versatile").is_none());
        assert!(price_for("openrouter", "anthropic/claude-sonnet-4.5").is_none());
        assert!(price_for("openrouter", "openai/gpt-5").is_none());
        assert!(price_for("cerebras", "gpt-oss-120b").is_none());
        assert!(price_for("nvidia", "nvidia/nemotron-3-ultra-550b-a55b").is_none());
        // Paid list prices are not labelled free.
        assert!(!price_for("anthropic", "claude-sonnet-4-5").unwrap().free_tier);
    }

    #[test]
    fn unknown_model_cost_is_none_not_zero() {
        let u = Usage::default();
        assert!(cost_for("anthropic", "claude-future-9", &u).is_none());
        assert!(cost_for("ollama", "llama3.1", &u).is_none());
    }
}
