//! Model pricing table (USD per 1M tokens, input / output).
//!
//! Prices are the providers' published list prices as of 2026-11.
//! Prices change — check the provider's pricing page before budgeting
//! real money. A model that is not in this table has **unknown** cost:
//! the harness reports `None` and never invents a number. Cache reads
//! are billed at the input price unless a cache price is listed.

use crate::types::Usage;

pub struct Price {
    pub input_per_m: f64,
    pub output_per_m: f64,
    pub cache_read_per_m: Option<f64>,
}

fn p(input: f64, output: f64) -> Price {
    Price {
        input_per_m: input,
        output_per_m: output,
        cache_read_per_m: None,
    }
}

fn pc(input: f64, output: f64, cache_read: f64) -> Price {
    Price {
        input_per_m: input,
        output_per_m: output,
        cache_read_per_m: Some(cache_read),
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
            if has("gemini-2.5-pro") || has("gemini-3-pro") {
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
        _ => None,
    }
}

/// Cost of one call, or `None` when the model price is unknown.
pub fn cost_for(provider: &str, model: &str, usage: &Usage) -> Option<f64> {
    let price = price_for(provider, model)?;
    let cache_read_price = price.cache_read_per_m.unwrap_or(price.input_per_m);
    // input_tokens from most APIs already includes cache reads for
    // OpenAI-style reporting but excludes them for Anthropic-style.
    // We bill conservatively: input at input price, cache reads at the
    // cache price when reported separately, output at output price.
    let cost = (usage.input_tokens as f64) * price.input_per_m / 1_000_000.0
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
    fn unknown_model_cost_is_none_not_zero() {
        let u = Usage::default();
        assert!(cost_for("anthropic", "claude-future-9", &u).is_none());
        assert!(cost_for("ollama", "llama3.1", &u).is_none());
    }
}
