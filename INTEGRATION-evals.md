# INTEGRATION.md — wiring `eval` into the harness (not yet applied)

This slice (`src/eval.rs`, `skills/release-check/SKILL.md`,
`tests/eval.rs`) is complete and tested on its own. The three
integrations below need files this slice does not own (`src/main.rs`,
`src/config.rs`); each patch gives the exact anchor text to match
and the exact code to insert. Nothing here changes `trace.rs`,
`verify.rs`, or `agent.rs` — `eval_span` uses the existing public
`Span` fields, the release-check classification reuses the existing
`CheckResult` fields, and the eval hooks call `EvalRunner` from
`main.rs` only.

## (a) `oah run --eval`

### 1. Import — anchor in `src/main.rs` (top imports)

```rust
use open_agent_harness::auth::{
    self, CredentialStore, Resolver, Source, StoredCredential,
};
```

Insert directly after it:

```rust
use open_agent_harness::eval::{eval_span, EvalRunner};
```

### 2. Flag — anchor in `src/main.rs`, `RunArgs`

```rust
    /// Where to write the OpenAgentEval-format trace (default: traces dir).
    #[arg(long)]
    trace_out: Option<PathBuf>,
```

Insert directly after it:

```rust
    /// Grade the run's own trace with OpenAgentEval after it finishes
    /// (`[eval] auto_eval` in oah.toml does the same without the flag).
    #[arg(long)]
    eval: bool,
```

### 3. Grade + append + fail the run — anchor in `src/main.rs`, `cmd_run` (non-interactive tail)

```rust
    let outcome = agent
        .run(&task, messages, Some(&mut writer), &mut events)
        .await?;
    let tp = trace_path(&args)?;
    std::fs::write(&tp, outcome.trace.to_json())?;
    print_outcome(&outcome, events.streamed);
    eprintln!("[oah] session: {}", session_path.display());
    eprintln!("[oah] trace (OpenAgentEval format): {}", tp.display());
    Ok(match outcome.stop {
        open_agent_harness::agent::AgentStop::Completed => 0,
        _ => 2,
    })
```

Replace with:

```rust
    let mut outcome = agent
        .run(&task, messages, Some(&mut writer), &mut events)
        .await?;
    let tp = trace_path(&args)?;
    std::fs::write(&tp, outcome.trace.to_json())?;
    print_outcome(&outcome, events.streamed);
    eprintln!("[oah] session: {}", session_path.display());
    eprintln!("[oah] trace (OpenAgentEval format): {}", tp.display());
    // --eval (or [eval] auto_eval): grade the run's own trace with
    // OpenAgentEval, append the eval span, and re-write the trace so
    // the grade is visible in the exported file.
    let eval_cfg = open_agent_harness::eval::load_eval_config();
    let mut eval_failed = false;
    if args.eval || eval_cfg.auto_eval {
        let runner = EvalRunner::from_config(&eval_cfg);
        let verdict = runner.run(&outcome.trace);
        eprintln!(
            "[oah] eval: {}/{} resolved{} — {}",
            verdict.resolved,
            verdict.total,
            verdict
                .dollars_per_resolved
                .map(|d| format!(" (${d:.2} per resolved)"))
                .unwrap_or_default(),
            if verdict.passed { "PASS" } else { "FAIL" }
        );
        if !verdict.passed {
            eval_failed = true;
        }
        outcome.trace.spans.push(eval_span(&verdict));
        std::fs::write(&tp, outcome.trace.to_json())?;
    }
    Ok(if eval_failed {
        // A run that fails its eval is reported as failed, not completed.
        2
    } else {
        match outcome.stop {
            open_agent_harness::agent::AgentStop::Completed => 0,
            _ => 2,
        }
    })
```

Notes:

- When no `oae` is found, `EvalRunner::run` returns the skipped
  verdict (`passed = false`), so `--eval` on a machine without
  OpenAgentEval exits 2 with the plain-text skip message — by
  design, never a faked pass.
- `EvalRunner::run` grades the trace as it stands at grading time
  (status already set by the loop). The eval span is appended after
  grading, so the eval never grades its own span.
- `--eval` is independent of the critic: a run can pass the critic
  and fail its eval (or vice versa); either failure exits 2.

## (b) Chat path writes its trace at exit

Today only `run` writes a trace (`cmd_run` non-interactive tail);
each chat turn's trace is discarded. Anchor in `src/main.rs`,
`cmd_run`, interactive branch — the opening-message block:

```rust
        if let Some(first) = &args.task {
            messages.push(Message::user_text(first.clone()));
            let mut events = PrintEvents { streamed: false };
            let outcome = agent
                .run("chat", messages.clone(), Some(&mut writer), &mut events)
                .await?;
            print_outcome(&outcome, events.streamed);
            messages = outcome.messages.clone();
        }
```

Replace with:

```rust
        // The chat path keeps only the last turn's trace (each turn
        // is a full run over the accumulated messages) and writes it
        // at exit, so a chat session is gradable like a run.
        let mut last_trace: Option<open_agent_harness::trace::Trace> = None;
        if let Some(first) = &args.task {
            messages.push(Message::user_text(first.clone()));
            let mut events = PrintEvents { streamed: false };
            let outcome = agent
                .run("chat", messages.clone(), Some(&mut writer), &mut events)
                .await?;
            print_outcome(&outcome, events.streamed);
            messages = outcome.messages.clone();
            last_trace = Some(outcome.trace);
        }
```

Anchor — the REPL loop's `Ok` arm:

```rust
                Ok(outcome) => {
                    print_outcome(&outcome, events.streamed);
                    messages = outcome.messages.clone();
                }
```

Replace with:

```rust
                Ok(outcome) => {
                    print_outcome(&outcome, events.streamed);
                    messages = outcome.messages.clone();
                    last_trace = Some(outcome.trace);
                }
```

Anchor — the end of the interactive branch:

```rust
        return Ok(0);
    }
    let task = args
```

Replace with:

```rust
        if let Some(trace) = last_trace {
            let tp = trace_path(&args)?;
            std::fs::write(&tp, trace.to_json())?;
            eprintln!("[oah] trace (OpenAgentEval format): {}", tp.display());
        }
        return Ok(0);
    }
    let task = args
```

Note: `--eval` grading of a chat session is a follow-up (grade
`last_trace` here the same way as (a)); this patch only makes the
trace exist to grade.

## (c) `oah verify --release-check`

### 1. Flag — anchor in `src/main.rs`, `Command::Verify`

```rust
    /// Run the configured honest checks, optionally with the revert test.
    Verify {
        /// Also run the revert test (checks must fail without the change).
        #[arg(long)]
        revert_test: bool,
        /// Working directory to verify.
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
```

Replace with:

```rust
    /// Run the configured honest checks, optionally with the revert test.
    Verify {
        /// Also run the revert test (checks must fail without the change).
        #[arg(long)]
        revert_test: bool,
        /// Working directory to verify.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Also print the release-check report (passed / failed /
        /// untested sections) after verify + canary.
        #[arg(long)]
        release_check: bool,
    },
```

### 2. Dispatch — anchor in `src/main.rs`, `main()`

```rust
        Command::Verify { revert_test, cwd } => cmd_verify(revert_test, cwd),
```

Replace with:

```rust
        Command::Verify {
            revert_test,
            cwd,
            release_check,
        } => cmd_verify(revert_test, cwd, release_check),
```

### 3. Signature + report — anchor in `src/main.rs`, `cmd_verify`

```rust
fn cmd_verify(revert_test: bool, cwd: Option<PathBuf>) -> Result<i32> {
```

Replace with:

```rust
fn cmd_verify(revert_test: bool, cwd: Option<PathBuf>, release_check: bool) -> Result<i32> {
```

Anchor — the tail of the plain-verify path:

```rust
    println!("verify: {}", if report.passed { "PASS" } else { "FAIL" });
    Ok(if report.passed { 0 } else { 1 })
}
```

Replace with:

```rust
    println!("verify: {}", if report.passed { "PASS" } else { "FAIL" });
    if release_check {
        print_release_check_report(&report);
    }
    Ok(if report.passed { 0 } else { 1 })
}
```

Add this function next to `cmd_verify` (no `verify.rs` changes —
it reuses `VerifyReport` / `CheckResult` as they are):

```rust
/// Release-check report (skills/release-check/SKILL.md step 6):
/// passed / failed / untested in separate sections, with the
/// "(none)" line printed so "nothing untested" is distinguishable
/// from "untested not reported".
///
/// "Untested" is precise: a check that was not executed (spawn
/// failed, exit code -1 — e.g. its command's binary is missing) or
/// that exited 0 having checked 0 items (a vacuous pass: no
/// evidence). A non-zero exit is FAILED even with 0 items checked,
/// because a non-zero exit is evidence of failure. Per-check
/// deliberate-fault canaries (names ending in
/// "(deliberate-fault canary)") are machinery checks, not
/// configured checks, and are excluded from the three sections.
fn print_release_check_report(report: &open_agent_harness::verify::VerifyReport) {
    let mut passed: Vec<&open_agent_harness::verify::CheckResult> = Vec::new();
    let mut failed: Vec<&open_agent_harness::verify::CheckResult> = Vec::new();
    let mut untested: Vec<(&open_agent_harness::verify::CheckResult, &str)> = Vec::new();
    for r in &report.results {
        if r.name.ends_with("(deliberate-fault canary)") {
            continue;
        }
        if r.exit_code == -1 {
            untested.push((r, "not executed: check command could not be started"));
        } else if r.exit_code == 0 && r.checked == 0 {
            untested.push((r, "0 items checked (vacuous pass — no evidence)"));
        } else if r.passed {
            passed.push(r);
        } else {
            failed.push(r);
        }
    }
    println!("release-check: {}", if failed.is_empty() && untested.is_empty() { "PASS" } else { "FAIL" });
    println!("passed:");
    if passed.is_empty() {
        println!("  (none)");
    }
    for r in passed {
        println!("  - {} — {} item(s) checked", r.name, r.checked);
    }
    println!("failed:");
    if failed.is_empty() {
        println!("  (none)");
    }
    for r in failed {
        println!("  - {} — {}", r.name, r.reason);
    }
    println!("untested:");
    if untested.is_empty() {
        println!("  (none)");
    }
    for (r, why) in untested {
        println!("  - {} — {why}", r.name);
    }
}
```

Notes:

- `--release-check` composes with the plain `verify` path only.
  With `--revert-test` the command returns early with the revert
  report, which is itself the release evidence (baseline +
  reverted tree); the three-section report is not printed there.
- The report never changes the exit code: `verify` already fails
  (exit 1) on a vacuous pass or a failed check. The report only
  re-labels vacuous passes as *untested* for the reader; the run
  still fails.

## (d) `[eval]` in `oah.toml` — `src/config.rs` patch (follow-up)

`eval.rs` already parses `[eval]` from the same file
(`eval_config_from_toml` / `load_eval_config`), so this is a
cleanliness follow-up, not a blocker: give `Config` a typed field
so `oah.toml` parsing lives in one place.

Anchor in `src/config.rs`, `Config`:

```rust
    pub critic: Option<CriticSection>,
```

Insert directly after it:

```rust
    pub eval: Option<EvalSection>,
```

Add next to `CriticSection`:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalSection {
    /// Grade every run's trace automatically (default false).
    #[serde(default)]
    pub auto_eval: bool,
    /// Path to an `oae` binary, or to an open-agent-eval checkout.
    /// Same meaning as the `OAH_OAE_PATH` env var; the config value
    /// wins when both are set.
    #[serde(default)]
    pub oae_path: Option<String>,
}
```

After this lands, `cmd_run` (patch (a)) should read the section
from the already-loaded `Config` instead of calling
`load_eval_config()`, and `EvalRunner::from_config` should take
`&EvalSection` (same shape as `EvalConfig`); `eval_config_from_toml`
/ `load_eval_config` in `eval.rs` can then be deleted. Until then,
the `eval.rs` helpers are the working path — do not delete them
before the `config.rs` patch lands.

## Verification for the integrator

After applying (a)–(c), from the repo root with the fake provider:

```sh
cargo test                                  # full suite stays green
cargo build
./target/debug/oah run --provider fake --script <script.json> \
    --eval "say hi"                         # exits 2 with the skip message when oae is absent
OAH_OAE_PATH=/home/hatch/workspace/open-agent-eval \
    ./target/debug/oah run --provider fake --script <script.json> \
    --eval "say hi"                         # grades via python3 -m openagenteval
./target/debug/oah verify --release-check   # three-section report
```
