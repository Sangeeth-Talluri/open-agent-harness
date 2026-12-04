//! End-to-end scripted demo: a fake provider drives the real agent
//! loop through tool use (write a file, run bash), then a token
//! budget stops the run, and the trace is exported in OpenAgentEval
//! format.
//!
//! This verifies the harness plumbing end to end. It makes no real
//! model calls and says nothing about model skill.
//!
//! Run: `cargo run --example demo` (or scripts/demo.sh).

use open_agent_harness::agent::{Agent, AgentConfig, NullEvents};
use open_agent_harness::providers::fake::FakeProvider;
use open_agent_harness::tools::{AllowGate, ToolContext, ToolRegistry};
use open_agent_harness::types::Message;
use std::sync::Arc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("oah-demo-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir)?;
    println!("demo workspace: {}", dir.display());

    // The script: step 1 writes a file, step 2 runs bash on it,
    // step 3 would keep going — but its token usage blows the budget,
    // so the harness stops the run before executing more tools.
    let script = serde_json::json!([
        {
            "text": "I'll create the file.",
            "tool_calls": [
                {"name": "write", "input": {"path": "hello.txt", "content": "hello from the harness demo\n"}}
            ],
            "input_tokens": 120, "output_tokens": 40
        },
        {
            "text": "Now let me look at it.",
            "tool_calls": [
                {"name": "bash", "input": {"argv": ["cat", "hello.txt"]}}
            ],
            "input_tokens": 200, "output_tokens": 30
        },
        {
            "text": "One more thing…",
            "tool_calls": [
                {"name": "bash", "input": {"argv": ["echo", "this never runs"]}}
            ],
            "input_tokens": 5000, "output_tokens": 40
        }
    ]);
    let provider = Arc::new(FakeProvider::from_json(&script.to_string())?);
    let registry = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
    let mut config = AgentConfig::default();
    config.token_budget = Some(1_000); // the budget that stops the run
    let mut agent = Agent::new(provider, "fake-1", registry, config);
    agent.tool_ctx = ToolContext {
        cwd: dir.clone(),
        bash_timeout_secs: 10,
        checkpoints: None,
        sandbox: open_agent_harness::sandbox::SandboxPolicy::off(),
    };

    let outcome = agent
        .run(
            "demo-task",
            vec![Message::user_text(
                "Create hello.txt and show me its contents.",
            )],
            None,
            &mut NullEvents,
        )
        .await?;

    println!("stop reason: {}", outcome.stop.as_str());
    println!("steps: {}", outcome.steps);
    println!(
        "tokens: {} in / {} out",
        outcome.usage.input_tokens, outcome.usage.output_tokens
    );
    println!(
        "cost: {}",
        outcome
            .cost_usd
            .map(|c| format!("${c:.4}"))
            .unwrap_or_else(|| "unknown (fake provider script set no prices)".to_string())
    );
    let written = std::fs::read_to_string(dir.join("hello.txt"))?;
    println!("hello.txt on disk: {}", written.trim());
    assert!(written.contains("hello from the harness demo"));

    let trace_file = dir.join("trace.json");
    std::fs::write(&trace_file, outcome.trace.to_json())?;
    println!("trace exported (OpenAgentEval format): {}", trace_file.display());
    println!(
        "trace spans: {}",
        outcome.trace.spans.len()
    );
    assert_eq!(outcome.stop.as_str(), "token_budget");
    println!("demo OK: loop ran tools, the token budget stopped it, trace exported.");
    Ok(())
}
