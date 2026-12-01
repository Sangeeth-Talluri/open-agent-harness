//! Integration tests for token economics (`src/economics.rs`):
//! the ledger + budget gate exercised end-to-end through `Agent`
//! with the scripted fake provider. No real model calls, no API
//! keys — the fake provider plays back fixed responses only.

use open_agent_harness::agent::{Agent, AgentConfig, AgentStop, NullEvents};
use open_agent_harness::economics::{
    dollars_per_resolved, limit_reached, DelegationEntry, DelegationLog, ProjectedStep,
    QueryBudget, SpendEntry, SpendLedger, StepKind,
};
use open_agent_harness::providers::fake::{FakeProvider, ScriptStep, ScriptToolCall};
use open_agent_harness::tools::{AllowGate, ToolRegistry};
use open_agent_harness::types::{Message, Usage};
use serde_json::json;
use std::sync::Arc;

fn agent_with(steps: Vec<ScriptStep>) -> Agent {
    let provider = Arc::new(FakeProvider::new(steps));
    let tools = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
    Agent::new(provider, "fake-1", tools, AgentConfig::default())
}

/// Record one ledger entry per `llm` span in the outcome's trace,
/// using the script's known per-step costs (the fake provider
/// reports them; the ledger keeps the honest-cost rule — a span
/// cost of 0.0 would mean "unknown", so unknown-cost runs are
/// covered by the separate test below instead).
fn ledger_from_outcome(
    outcome: &open_agent_harness::agent::RunOutcome,
    step_costs: &[f64],
) -> SpendLedger {
    let mut ledger = SpendLedger::new();
    let llm_spans: Vec<_> = outcome
        .trace
        .spans
        .iter()
        .filter(|s| s.kind == "llm")
        .collect();
    assert_eq!(llm_spans.len(), step_costs.len());
    for (span, cost) in llm_spans.iter().zip(step_costs.iter()) {
        let mut usage = Usage::default();
        usage.input_tokens = span.tokens_in;
        usage.output_tokens = span.tokens_out;
        ledger.record(SpendEntry::new(
            "fake",
            "fake-1",
            StepKind::Executor,
            &usage,
            Some(*cost),
            span.latency_ms,
        ));
    }
    ledger
}

#[tokio::test]
async fn ledger_matches_agent_outcome_end_to_end() {
    let agent = agent_with(vec![
        ScriptStep {
            text: Some("working".into()),
            tool_calls: vec![ScriptToolCall {
                name: "bash".into(),
                input: json!({"argv": ["echo", "hi"]}),
            }],
            input_tokens: 100,
            output_tokens: 50,
            cost_usd: Some(0.001),
        },
        ScriptStep {
            text: Some("done".into()),
            tool_calls: vec![],
            input_tokens: 200,
            output_tokens: 50,
            cost_usd: Some(0.002),
        },
    ]);
    let outcome = agent
        .run("econ-t1", vec![Message::user_text("say hi")], None, &mut NullEvents)
        .await
        .unwrap();
    assert_eq!(outcome.stop, AgentStop::Completed);
    assert_eq!(outcome.final_text, "done");

    let ledger = ledger_from_outcome(&outcome, &[0.001, 0.002]);
    let (usage, cost) = ledger.totals();
    // The ledger must agree with what the agent itself reports.
    assert_eq!(usage, outcome.usage);
    assert_eq!(cost, outcome.cost_usd);
    assert_eq!(cost, Some(0.003));
    assert_eq!(ledger.total_tokens(), 400);

    // The spent-vs-budget line the CLI will print (see INTEGRATION.md).
    assert_eq!(
        ledger.spent_vs_budget(Some(0.50)),
        "$0.0030 spent / $0.5000 budget (0.6%)"
    );

    // Gate: the next step is affordable under a $0.50 cap for a
    // priced model, and the spend-limit event has not fired.
    let budget = QueryBudget {
        max_tokens: Some(10_000),
        max_cost_usd: Some(0.50),
        max_subagents: Some(2),
        max_steps: Some(50),
        keep_warm: false,
    };
    let mut next = ProjectedStep::new("anthropic", "claude-sonnet-4-5", StepKind::Executor);
    next.estimated_input_tokens = 1_000;
    next.estimated_output_tokens = 100;
    next.tokens_spent_so_far = usage.total();
    next.cost_spent_so_far = cost;
    next.steps_so_far = outcome.steps;
    assert!(budget.check_before_step(&next).is_ok());
    assert!(limit_reached("econ-t1", &ledger, 0.50).is_none());

    // Dollars-per-resolved for this one resolved task.
    assert_eq!(dollars_per_resolved(cost, 1, 1), Some(0.003));
}

#[tokio::test]
async fn unknown_cost_run_stays_unknown_and_gate_refuses_it() {
    let agent = agent_with(vec![ScriptStep {
        text: Some("done".into()),
        tool_calls: vec![],
        input_tokens: 100,
        output_tokens: 50,
        cost_usd: None, // fake provider reports no cost
    }]);
    let outcome = agent
        .run("econ-t2", vec![Message::user_text("x")], None, &mut NullEvents)
        .await
        .unwrap();
    assert_eq!(outcome.stop, AgentStop::Completed);
    assert_eq!(outcome.cost_usd, None, "unknown cost must stay unknown");

    // Ledger fed with the unknown-cost step: totals stay unknown.
    let mut ledger = SpendLedger::new();
    let mut usage = Usage::default();
    usage.input_tokens = 100;
    usage.output_tokens = 50;
    ledger.record(SpendEntry::new(
        "fake",
        "fake-1",
        StepKind::Executor,
        &usage,
        None,
        1.0,
    ));
    assert_eq!(ledger.totals().1, None);
    assert!(limit_reached("econ-t2", &ledger, 0.01).is_none());
    assert_eq!(dollars_per_resolved(ledger.spent_usd(), 1, 1), None);

    // And the cost-capped gate refuses the next step: "fake-1" has
    // no known price in pricing.rs, so a cost-capped run must not
    // spend on it blindly.
    let budget = QueryBudget {
        max_tokens: None,
        max_cost_usd: Some(0.50),
        max_subagents: None,
        max_steps: None,
        keep_warm: false,
    };
    let mut next = ProjectedStep::new("fake", "fake-1", StepKind::Executor);
    next.estimated_input_tokens = 100;
    next.cost_spent_so_far = Some(0.0);
    let err = budget.check_before_step(&next).unwrap_err();
    assert!(err.to_string().contains("unknown price"));
}

#[tokio::test]
async fn gate_blocks_tiny_budget_after_a_real_run() {
    let agent = agent_with(vec![ScriptStep {
        text: Some("done".into()),
        tool_calls: vec![],
        input_tokens: 100,
        output_tokens: 50,
        cost_usd: Some(0.001),
    }]);
    let outcome = agent
        .run("econ-t3", vec![Message::user_text("x")], None, &mut NullEvents)
        .await
        .unwrap();
    let ledger = ledger_from_outcome(&outcome, &[0.001]);

    // A $0.0005 cap is already exceeded by the $0.001 spent:
    // the limit event fires and the gate blocks the next step.
    let ev = limit_reached("econ-t3", &ledger, 0.0005).unwrap();
    assert_eq!(ev.at_step, 1);
    assert_eq!(ev.spent_usd, Some(0.001));
    let budget = QueryBudget {
        max_tokens: None,
        max_cost_usd: Some(0.0005),
        max_subagents: None,
        max_steps: None,
        keep_warm: false,
    };
    let mut next = ProjectedStep::new("anthropic", "claude-sonnet-4-5", StepKind::Executor);
    next.estimated_input_tokens = 10;
    next.estimated_output_tokens = 10;
    next.cost_spent_so_far = ledger.spent_usd();
    next.steps_so_far = outcome.steps;
    assert!(budget.check_before_step(&next).is_err());
}

#[test]
fn delegation_log_roundtrip_from_agent_task_ids() {
    let dir = std::env::temp_dir().join(format!("oah-econ-it-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = DelegationLog::open(&dir.join("delegations.jsonl")).unwrap();
    log.log(&DelegationEntry {
        task: "child task".into(),
        parent_task_id: "econ-t1".into(),
        depth: 1,
        tokens_spent: 500,
        cost_usd: Some(0.004),
        reason: "independent research chunk".into(),
        outcome: "completed".into(),
    })
    .unwrap();
    assert_eq!(log.load().unwrap().len(), 1);
    assert_eq!(log.total_cost_for("econ-t1").unwrap(), Some(0.004));
    std::fs::remove_dir_all(&dir).ok();
}
