# INTEGRATION.md — wiring token economics into the loop

Status: **library only — nothing in this file is wired yet.**
`src/economics.rs` (plus `tests/economics.rs`) is complete and tested,
but `src/agent.rs` and `src/main.rs` were deliberately NOT edited in
this slice. This file gives the exact insertion points for the
coordinator slice, with anchor text copied verbatim from the code at
base `b557423` (+ this slice). Apply each block in order; after each
one, run `cargo test`.

Design source: `docs/plans/unified-loop-orchestrator.md` §3 (Token
economics) and the Dec 1 agent-ecosystem scan adoption points
(per-query budgets, delegation log, cache-safe compression,
keep-warm, spend limits observable).

Conventions used below: `SpendLedger`, `QueryBudget`,
`ProjectedStep`, `SpendEntry`, `StepKind`, `DelegationLog`,
`DelegationEntry`, `SpendLimitEvent`, `limit_reached`,
`CacheReport`, `dollars_per_resolved` all live in
`crate::economics` (exported from the crate root via
`pub mod economics;` in `src/lib.rs`).

---

## 1. `src/agent.rs` — own a ledger + budget for the run

### 1a. Anchor (in `Agent::run`, just after the trace builder setup)

```rust
        let mut builder = TraceBuilder::new(task_id, &self.model);
        builder.trace.meta["provider"] = json!(self.provider.id());
        builder.trace.meta["depth"] = json!(self.depth);
        let mut total_usage = Usage::default();
        let mut total_cost: Option<f64> = Some(0.0);
```

Insert after `let mut total_cost: Option<f64> = Some(0.0);`:

```rust
        // Token economics (§3): per-step ledger + the mechanical gate.
        // The ledger is the source of truth for spend; total_usage /
        // total_cost stay as the existing running accumulators and
        // must agree with ledger.totals() at the end of the run.
        let mut ledger = SpendLedger::new();
        let query_budget = QueryBudget::from_agent_config(&self.config);
        let mut subagents_spawned = 0usize;
        // Lazily opened on first delegation; None keeps runs without
        // subagents from creating the file.
        let mut delegation_log: Option<DelegationLog> = None;
```

Add the import at the top of `agent.rs` (with the other `crate::` imports):

```rust
use crate::economics::{
    limit_reached, DelegationEntry, DelegationLog, ProjectedStep, QueryBudget, SpendEntry,
    SpendLimitEvent, SpendLedger, StepKind,
};
```

### 1b. Anchor (per LLM step, right after the response is received)

```rust
            let latency = started.elapsed().as_secs_f64() * 1000.0;
            total_usage.add(&resp.usage);
            match (total_cost, resp.cost_usd) {
                (Some(acc), Some(c)) => total_cost = Some(acc + c),
                _ => total_cost = None,
            }
```

Insert after the `match (total_cost, resp.cost_usd) { … }` block,
before `let mut llm_span = Span::new("llm", "chat");`:

```rust
            // Record this step in the economics ledger. Kind is
            // Executor for the main loop; the critic call below
            // records StepKind::Critic, subagent runs record
            // StepKind::Subagent in run_subagent (see §1e).
            ledger.record(SpendEntry::new(
                self.provider.id(),
                &self.model,
                StepKind::Executor,
                &resp.usage,
                resp.cost_usd,
                latency,
            ));
```

Note: `resp.cost_usd` is `Option<f64>` already — pass it through
unchanged. Do NOT convert `None` to `0.0` here; the ledger's honest-
cost rule depends on `None` staying `None`. (The trace span below
already does `resp.cost_usd.unwrap_or(0.0)` with
`meta.cost_unknown` marking it — that is the trace's rule, not the
ledger's.)

### 1c. Anchor (the mechanical gate — before any tool runs)

```rust
            // Budgets are checked before any tool runs.
            if let Some(budget) = self.config.token_budget {
                if total_usage.total() > budget {
                    stop = AgentStop::TokenBudget;
                    break;
                }
            }
            if let (Some(budget), Some(cost)) = (self.config.cost_budget_usd, total_cost) {
                if cost > budget {
                    stop = AgentStop::CostBudget;
                    break;
                }
            }
```

Keep the existing checks (they are the retrospective stop: spend
already over budget). Add the *prospective* gate immediately after
them, before `let tool_uses = resp.message.tool_uses();`:

```rust
            // Prospective gate (§3): refuse the NEXT step before any
            // tool executes when its projected cost would exceed the
            // remaining budget. This is what stops a run, not warns.
            // Estimated input = current context estimate; estimated
            // output = the configured per-call cap.
            if query_budget.max_cost_usd.is_some()
                || query_budget.max_tokens.is_some()
                || query_budget.max_steps.is_some()
            {
                let mut projected = ProjectedStep::new(
                    self.provider.id(),
                    &self.model,
                    StepKind::Executor,
                );
                projected.estimated_input_tokens =
                    crate::types::estimate_tokens(&messages);
                projected.estimated_output_tokens = self.config.max_tokens as u64;
                let (spent_usage, spent_cost) = ledger.totals();
                projected.tokens_spent_so_far = spent_usage.total();
                projected.cost_spent_so_far = spent_cost;
                projected.steps_so_far = steps;
                projected.subagents_so_far = subagents_spawned;
                projected.spawns_subagent =
                    tool_uses_will_spawn_subagent(&resp); // see note below
                if let Err(e) = query_budget.check_before_step(&projected) {
                    // A gate refusal is a budget stop, not a crash:
                    // record it observably (see §1d) and break.
                    stop = if query_budget.max_cost_usd.is_some()
                        && (e.to_string().contains("cost budget")
                            || e.to_string().contains("unknown price"))
                    {
                        AgentStop::CostBudget
                    } else {
                        AgentStop::TokenBudget
                    };
                    warnings.push(format!("budget gate stopped the run: {e}"));
                    break;
                }
            }
```

Note on `tool_uses_will_spawn_subagent`: `resp` is in scope here
(the gate sits after `final_text = resp.message.text();` and before
`let tool_uses = …`). Implement as a tiny helper or inline it:

```rust
let spawns_subagent = resp.message.tool_uses().iter().any(|(_, name, _)| name == TASK_TOOL_NAME)
    && self.config.enable_subagents
    && self.depth < self.config.max_subagent_depth;
```

— and set `projected.spawns_subagent = spawns_subagent;`. The
`max_subagents` check only fires for steps that would actually spawn,
so a plain executor step is never blocked by the subagent cap.

Gate-refusal → stop mapping: the gate's error message names the
limit (`"cost budget exceeded"`, `"token budget exceeded"`,
`"step cap reached"`, `"subagent cap reached"`, `"unknown price"`).
The snippet above maps cost-budget and unknown-price refusals to
`AgentStop::CostBudget` (an unknown-price refusal only happens in
cost-capped mode) and everything else to `AgentStop::TokenBudget` —
keep the `warnings.push(...)` line so the reason is visible in
`print_outcome`.

### 1d. Anchor (spend-limit observable — where the loop breaks on budget)

When the loop stops on `AgentStop::TokenBudget` or
`AgentStop::CostBudget` (either the existing retrospective checks in
§1c or the gate refusal), attach the event to trace meta so the cap
is observable, not silent. Insert just before the critic section,
i.e. before the line:

```rust
        // Cross-family critic (advisory unless configured blocking).
```

Insert:

```rust
        // Spend-limit observable (§3): if the run stopped on a
        // budget, put the event in trace meta. A reader of the trace
        // can then tell a capped run from one that simply ended.
        if matches!(stop, AgentStop::CostBudget | AgentStop::TokenBudget) {
            if let Some(budget) = self.config.cost_budget_usd {
                if let Some(event) = limit_reached(task_id, &ledger, budget) {
                    builder.trace.meta["spend_limit"] =
                        serde_json::from_str(&event.to_json()).unwrap_or_default();
                }
            }
            builder.trace.meta["spent_vs_budget"] =
                json!(ledger.spent_vs_budget(self.config.cost_budget_usd));
        }
```

### 1e. Anchor (subagent delegation — `run_subagent`)

```rust
                    match self.run_subagent(task_id, &sub_task, events).await {
                        Ok((text, trace)) => (text, false, Some(trace)),
                        Err(e) => (format!("subagent failed: {e}"), true, None),
                    }
```

`run_subagent` currently returns `(String, Trace)` only, so the
parent cannot see the child's spend. Change its return to also carry
the child's outcome spend — minimal option: return
`(String, Trace, Usage, Option<f64>)` and update the single call
site above plus the `Ok((text, trace))` arm. In the call site, after
a successful child run:

```rust
                        Ok((text, trace, child_usage, child_cost)) => {
                            subagents_spawned += 1;
                            // Attribute the delegated spend to this
                            // parent task in the JSONL log.
                            if delegation_log.is_none() {
                                delegation_log = DelegationLog::open_default().ok();
                            }
                            if let Some(log) = &delegation_log {
                                let _ = log.log(&DelegationEntry {
                                    task: sub_task.clone(),
                                    parent_task_id: task_id.to_string(),
                                    depth: self.depth + 1,
                                    tokens_spent: child_usage.total(),
                                    cost_usd: child_cost,
                                    reason: "task tool delegation".into(),
                                    outcome: "completed".into(),
                                });
                            }
                            // The child run is one subagent step in
                            // the parent's ledger.
                            ledger.record(SpendEntry::new(
                                self.provider.id(),
                                &self.model,
                                StepKind::Subagent,
                                &child_usage,
                                child_cost,
                                0.0, // child latency is inside its own spans
                            ));
                            (text, false, Some(trace))
                        }
```

And inside `run_subagent`, change the final line:

```rust
        Ok((outcome.final_text.clone(), outcome.trace))
```

to:

```rust
        Ok((
            outcome.final_text.clone(),
            outcome.trace,
            outcome.usage,
            outcome.cost_usd,
        ))
```

On the `Err(e)` arm, log the delegation with
`outcome: format!("failed: {e}")`, `tokens_spent: 0`,
`cost_usd: None` (unknown — the child never reported spend), and
still increment `subagents_spawned` (a spawn was attempted against
the cap). Do NOT record a ledger entry on failure — no LLM step
completed.

### 1f. Anchor (critic call — record its spend as Critic)

In the critic block:

```rust
                match run_critic(critic, task_id, &final_text).await {
                    Ok((review, usage, cost)) => {
                        total_usage.add(&usage);
```

Insert after the `match (total_cost, cost) { … }` inside that arm:

```rust
                        ledger.record(SpendEntry::new(
                            critic.provider.id(),
                            &critic.model,
                            StepKind::Critic,
                            &usage,
                            cost,
                            0.0, // run_critic does not time the call; add timing there if wanted
                        ));
```

### 1g. Anchor (end of run — keep `RunOutcome` consistent)

No `RunOutcome` field changes are needed in this wiring step:
`usage` and `cost_usd` already come from the existing accumulators.
Add a debug assertion (or a unit test in `agent.rs`) that they agree
with the ledger, so a future drift is caught:

```rust
        debug_assert_eq!(ledger.totals().0, total_usage);
        debug_assert_eq!(ledger.spent_usd(), total_cost);
```

Place immediately before `let cost_unknown = total_cost.is_none();`.
If the assertion ever fires, the ledger recording point in §1b/§1e/§1f
is incomplete — fix the recording, not the assertion.

Optional follow-up (not required for the gate): expose the ledger on
`RunOutcome` (e.g. a `spend_ledger: SpendLedger` field) so `main.rs`
can print from it directly instead of recomputing from
`outcome.usage` / `outcome.cost_usd`. If added, `print_outcome`
(§2) can call `outcome.spend_ledger.spent_vs_budget(...)` verbatim.

---

## 2. `src/main.rs` — print the spent-vs-budget line

### 2a. Anchor (`print_outcome`)

```rust
fn print_outcome(outcome: &open_agent_harness::agent::RunOutcome, streamed: bool) {
    if !streamed && !outcome.final_text.is_empty() {
        println!("{}", outcome.final_text);
    }
    eprintln!(
        "\n[oah] stop: {} | steps: {} | tokens: {} in / {} out | cost: {} | compactions: {}",
        outcome.stop.as_str(),
        outcome.steps,
        outcome.usage.input_tokens,
        outcome.usage.output_tokens,
        outcome
            .cost_usd
            .map(|c| format!("${c:.4}"))
            .unwrap_or_else(|| "unknown".to_string()),
        outcome.compactions,
    );
```

Insert after that `eprintln!(…)` block (before `for w in &outcome.warnings`):

```rust
    // Token economics (§3): the spent-vs-budget line at the end of
    // every run. The budget comes from the same flags that set the
    // AgentConfig budgets (--budget-tokens / --budget-cost); see §2b.
    // Rebuilt here from the outcome because RunOutcome does not (yet)
    // carry the SpendLedger — see §1g for the alternative.
    let mut ledger = open_agent_harness::economics::SpendLedger::new();
    for span in outcome.trace.spans.iter().filter(|s| s.kind == "llm") {
        let mut usage = open_agent_harness::types::Usage::default();
        usage.input_tokens = span.tokens_in;
        usage.output_tokens = span.tokens_out;
        // Span cost 0.0 means "unknown" per the trace's honest-cost
        // rule, so it cannot be fed back as Some(0.0): recover the
        // known/unknown bit from trace meta instead.
        let cost_unknown = outcome
            .trace
            .meta
            .get("cost_unknown")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        ledger.record(open_agent_harness::economics::SpendEntry::new(
            "unknown",
            &outcome.trace.model,
            open_agent_harness::economics::StepKind::Executor,
            &usage,
            if cost_unknown { None } else { Some(span.cost_usd) },
            span.latency_ms,
        ));
    }
    // TODO(coordinator): prefer outcome.spend_ledger once §1g lands;
    // this reconstruction is lossy (per-step model/provider are not
    // in the span) and exists only so the line prints before then.
    eprintln!("[oah] spend: {}", ledger.spent_vs_budget(args_budget_cost()));
```

`args_budget_cost()` is a placeholder for the run's cost budget.
`print_outcome` currently takes only `(outcome, streamed)`, so
either (a) thread the budget through — change the signature to
`print_outcome(outcome, streamed, budget_cost_usd: Option<f64>)` and
update its three call sites (`cmd_run` chat first-message, chat loop,
and run path) to pass `setup.agent_config.cost_budget_usd` — or
(b) read it off `outcome` once §1g exposes the ledger. Option (a)
is the smaller change; do that.

With option (a), the inserted line becomes:

```rust
    eprintln!(
        "[oah] spend: {}",
        ledger.spent_vs_budget(budget_cost_usd)
    );
```

and the `cmd_run` call sites change from `print_outcome(&outcome, events.streamed);`
to `print_outcome(&outcome, events.streamed, setup.agent_config.cost_budget_usd);`
(three sites — grep `print_outcome(&outcome` in `main.rs`).

### 2b. Anchor (flags — NO new flag needed)

The flags already exist; do NOT add `--budget-usd`:

```rust
    #[arg(long)]
    budget_tokens: Option<u64>,
    #[arg(long)]
    budget_cost: Option<f64>,
```

mapped in `setup()` by:

```rust
    if let Some(v) = args.budget_tokens {
        agent_config.token_budget = Some(v);
    }
    if let Some(v) = args.budget_cost {
        agent_config.cost_budget_usd = Some(v);
    }
```

`QueryBudget::from_agent_config` (§1a) picks these up, so
`oah run --budget-cost 0.50 --budget-tokens 100000 "task"` already
feeds the gate — no CLI change. (The design doc's `--budget-usd`
one-line form is the same flag under its existing `--budget-cost`
name; renaming it would break the existing CLI surface.)

Optional follow-up, not in this slice: `--budget-subagents N` and
`--keep-warm` flags mapping to `QueryBudget.max_subagents` /
`keep_warm`. Those need a `QueryBudget` field on `AgentConfig` (or
on `RunArgs` → `QueryBudget` construction in `make_agent`) — a
small config change, listed here so it is not silently invented
later.

---

## 3. Cache report + keep-warm (no new machinery)

- After a run, the cache saving is one call — no loop changes:
  `ledger.cache_report(&provider_id, &model)` returns a
  `CacheReport` (`read_tokens`, `write_tokens`,
  `estimated_saved_usd`). Print it in `print_outcome` next to the
  spend line when `read_tokens > 0`.
- `keep_warm` is a policy flag on `QueryBudget` only. The rule is
  documented on the field in `src/economics.rs`: never re-send a
  full unchanged prefix when a cache read is available, and
  compaction must be cache-safe (summaries replace only non-cached
  tail content). Enforcing it inside `compact_messages`
  (`agent.rs`) is a later slice: compaction currently drops the
  middle of the message list, which can include cached prefix
  content. Do NOT claim keep-warm is enforced until that slice
  lands.

---

## 4. `dollars_per_resolved` (eval reporting, no loop changes)

For the auto-eval slice (`oah run --eval`): after grading, call

```rust
let dpr = dollars_per_resolved(outcome.cost_usd, resolved, total);
```

where `resolved`/`total` come from the eval result. `None` means
"no per-task figure" (unknown cost or nothing resolved) — print
`"unknown"` in that case, never `$0.00`.

---

## 5. What this slice deliberately did NOT do

- Did not edit `agent.rs`, `main.rs`, `pricing.rs`, `trace.rs`, or
  `Cargo.toml` (per the slice limits).
- Did not add a `--budget-usd` alias or any new CLI flag.
- Did not add MCP, memory/KG, auto-eval, or one-model-default work.
- Did not change the trace format: the spend-limit event goes in
  existing `trace.meta` (`spend_limit`, `spent_vs_budget` keys),
  which `oae` ignores as extra meta — no exporter change needed.
- Did not make compaction cache-safe or implement keep-warm
  enforcement (policy note + accounting only, §3).
- Did not change `RunOutcome` (no new field yet — see §1g).

## 6. Verification after wiring

1. `cargo test` (dev build) — all pre-existing tests plus
   `src/economics.rs` unit tests and `tests/economics.rs` must stay green.
2. `cargo run -- run --provider fake --script <script.json> --budget-cost 0.0001 "task"`
   with a script whose known cost exceeds the cap: expect stop
   `cost_budget`, a `spend_limit` object in the trace JSON, and the
   `[oah] spend: …` line on stderr.
3. Same run with an unpriced model (`--provider fake` is unpriced
   by definition) and `--budget-cost` set: expect the gate to refuse
   before the first tool runs, with the "unknown price" message in
   warnings.
