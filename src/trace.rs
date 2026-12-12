//! Trace export in OpenAgentEval's canonical trace format, so runs
//! can be graded with `oae` (github.com/Sangeeth-Talluri/open-agent-eval):
//!
//! ```json
//! { "task_id": ..., "agent": ..., "model": ..., "trace_id": ...,
//!   "started_at": ..., "status": "completed|failed|incomplete",
//!   "final_output": ..., "final_state": ..., "meta": {...},
//!   "spans": [ { "kind": "llm|tool|agent|other", "name": ...,
//!     "inputs": ..., "outputs": ..., "tokens_in": 0, "tokens_out": 0,
//!     "cost_usd": 0.0, "latency_ms": 0.0, "error": null,
//!     "children": [], "meta": {} } ] }
//! ```
//!
//! Honest cost rule (shared with OpenSoftwareFactory's exporter):
//! when any call's price is unknown, span costs are exported as 0.0
//! and `meta.cost_unknown` is set to true — 0.0 there means
//! "unknown", never "free".

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
pub struct Span {
    pub kind: String,
    pub name: String,
    pub inputs: Value,
    pub outputs: Value,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cost_usd: f64,
    pub latency_ms: f64,
    pub error: Option<String>,
    pub children: Vec<Span>,
    pub meta: Value,
}

/// Per-request metering for an `llm` span's `meta`: which provider
/// and model actually served this one request (a run can switch
/// models mid-flight, so the trace-level model is not enough),
/// the canonical model name for summing cost across providers,
/// the catalogued context window (null when unknown — never
/// guessed), and this request's own cost. `cost_usd` is null and
/// `cost_unknown` true when the price is unknown: null means
/// "unknown", never "free" (the span's numeric `cost_usd` field
/// keeps the export format's 0.0-for-unknown convention).
pub fn request_meta(provider: &str, model: &str, cost_usd: Option<f64>) -> Value {
    request_meta_usage(provider, model, cost_usd, None)
}

/// `request_meta` plus the request's token usage, cached tokens
/// included — cache behaviour is invisible in tokens_in/out
/// alone, and it is where the money difference lives.
pub fn request_meta_usage(
    provider: &str,
    model: &str,
    cost_usd: Option<f64>,
    usage: Option<&crate::types::Usage>,
) -> Value {
    let window = crate::spec::model_caps(provider, model).and_then(|c| c.context_window);
    serde_json::json!({
        "provider": provider,
        "model": model,
        "canonical_model": crate::spec::canonical_model_name(model),
        "context_window_size": window,
        "cost_usd": cost_usd,
        "cost_unknown": cost_usd.is_none(),
        "cache_read_tokens": usage.map(|u| u.cache_read_tokens),
        "cache_write_tokens": usage.map(|u| u.cache_write_tokens),
    })
}

impl Span {
    pub fn new(kind: &str, name: &str) -> Self {
        Span {
            kind: kind.to_string(),
            name: name.to_string(),
            inputs: Value::Null,
            outputs: Value::Null,
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: 0.0,
            latency_ms: 0.0,
            error: None,
            children: Vec::new(),
            meta: Value::Object(Default::default()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Trace {
    pub task_id: String,
    pub agent: String,
    pub model: String,
    pub spans: Vec<Span>,
    pub final_output: Value,
    pub final_state: Value,
    pub status: String,
    pub trace_id: String,
    pub started_at: f64,
    pub meta: Value,
}

impl Trace {
    /// Compact single-line JSON: OpenAgentEval's loader reads trace
    /// files as JSONL (one trace per line), so the export must be a
    /// single line.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn total_tokens(&self) -> u64 {
        fn walk(s: &Span) -> u64 {
            s.tokens_in + s.tokens_out + s.children.iter().map(walk).sum::<u64>()
        }
        self.spans.iter().map(walk).sum()
    }
}

pub struct TraceBuilder {
    pub trace: Trace,
}

impl TraceBuilder {
    pub fn new(task_id: &str, model: &str) -> Self {
        let started_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        TraceBuilder {
            trace: Trace {
                task_id: task_id.to_string(),
                agent: format!("open-agent-harness {}", env!("CARGO_PKG_VERSION")),
                model: model.to_string(),
                spans: Vec::new(),
                final_output: Value::Null,
                final_state: Value::Null,
                status: "incomplete".to_string(),
                trace_id: uuid::Uuid::new_v4().simple().to_string()[..16].to_string(),
                started_at,
                meta: serde_json::json!({}),
            },
        }
    }

    pub fn push(&mut self, span: Span) {
        self.trace.spans.push(span);
    }

    pub fn finish(mut self, status: &str, final_output: Value, cost_unknown: bool) -> Trace {
        self.trace.status = status.to_string();
        self.trace.final_output = final_output;
        if cost_unknown {
            self.trace.meta["cost_unknown"] = Value::Bool(true);
        }
        self.trace
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trace_shape_matches_oae_canonical_fields() {
        let mut b = TraceBuilder::new("task-1", "fake-1");
        let mut s = Span::new("llm", "chat");
        s.tokens_in = 10;
        s.tokens_out = 5;
        s.inputs = json!({"messages": 1});
        b.push(s);
        let trace = b.finish("completed", json!("done"), true);
        let v: Value = serde_json::from_str(&trace.to_json()).unwrap();
        // The exact field names OpenAgentEval's Trace.from_dict reads.
        for field in [
            "task_id", "agent", "model", "spans", "final_output", "final_state", "status",
            "trace_id", "started_at", "meta",
        ] {
            assert!(v.get(field).is_some(), "missing trace field {field}");
        }
        let span = &v["spans"][0];
        for field in [
            "kind", "name", "inputs", "outputs", "tokens_in", "tokens_out", "cost_usd",
            "latency_ms", "error", "children", "meta",
        ] {
            assert!(span.get(field).is_some(), "missing span field {field}");
        }
        assert_eq!(v["meta"]["cost_unknown"], json!(true));
        assert_eq!(trace.total_tokens(), 15);
    }

    #[test]
    fn request_meta_meters_one_request_honestly() {
        let known = request_meta("bedrock", "anthropic.claude-sonnet-4-5-20250929", Some(0.012));
        assert_eq!(known["provider"], "bedrock");
        assert_eq!(known["canonical_model"], "claude-sonnet-4-5");
        assert_eq!(known["context_window_size"], 200_000);
        assert_eq!(known["cost_usd"], json!(0.012));
        assert_eq!(known["cost_unknown"], json!(false));
        // Unknown price and uncatalogued window stay null — a
        // metering record must never invent either number.
        let unknown = request_meta("ollama", "some-local-model", None);
        assert!(unknown["cost_usd"].is_null());
        assert_eq!(unknown["cost_unknown"], json!(true));
        assert!(unknown["context_window_size"].is_null());
    }
}
