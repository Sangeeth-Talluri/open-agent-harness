//! Integration tests for the orchestrator slice: `oah orchestrate`
//! end-to-end with the scripted fake provider, `oah init`, the
//! built-in demo fallback, and `--single-model`.
//!
//! No real model calls, no API keys: the child `oah` processes run
//! with an isolated HOME and all known credential env vars removed.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn oah_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oah"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("oah-orch-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Isolate the child from real config/credentials: its HOME is the
/// temp dir, and every known API-key env var is removed.
fn clean_env(cmd: &mut Command, home: &Path) {
    cmd.env("HOME", home);
    cmd.env_remove("XDG_CONFIG_HOME");
    cmd.env_remove("XDG_DATA_HOME");
    for var in [
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "MISTRAL_API_KEY",
        "COHERE_API_KEY",
        "XAI_API_KEY",
        "DEEPSEEK_API_KEY",
        "GROQ_API_KEY",
        "TOGETHER_API_KEY",
        "FIREWORKS_API_KEY",
        "OPENROUTER_API_KEY",
        "PERPLEXITY_API_KEY",
        "AZURE_OPENAI_API_KEY",
        "OAH_CUSTOM_API_KEY",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_BEARER_TOKEN_BEDROCK",
    ] {
        cmd.env_remove(var);
    }
}

fn combined(out: &Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stdout).to_string();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

const CONTRACT_MD: &str = r#"# Build contract

## Result

Add a health endpoint.

## Inputs

- src/main.rs

## Constraints

- No new dependencies.

## Ownership

- src/main.rs: executor

## Proof

- cargo test
- oah verify
"#;

#[test]
fn orchestrate_fake_end_to_end() {
    let dir = temp_dir("orchestrate");
    std::fs::write(dir.join("README.md"), "# demo workspace\n").unwrap();
    std::fs::write(dir.join("contract.md"), CONTRACT_MD).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("demo-orchestrate.json");

    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .args([
            "orchestrate",
            "Add a health endpoint",
            "--contract",
            "contract.md",
            "--provider",
            "fake",
            "--script",
        ])
        .arg(&script)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(
        out.status.success(),
        "orchestrate should ship the demo run; output:\n{text}"
    );
    for needle in [
        "phase plan",
        "phase: plan",
        "phase: build",
        "phase: test",
        "phase: review",
        "checkpoint",
        "gate review -> ship: pass",
        "SHIP: all phase gates pass",
    ] {
        assert!(text.contains(needle), "missing '{needle}' in:\n{text}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn orchestrate_rejects_invalid_contract() {
    let dir = temp_dir("bad-contract");
    std::fs::write(dir.join("contract.md"), "## Result\nDo a thing.\n").unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("demo-orchestrate.json");

    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .args([
            "orchestrate",
            "Do a thing",
            "--contract",
            "contract.md",
            "--provider",
            "fake",
            "--script",
        ])
        .arg(&script)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(!out.status.success(), "invalid contract must fail; output:\n{text}");
    assert!(text.contains("build contract is missing"), "output:\n{text}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn init_writes_working_config_and_refuses_overwrite() {
    let dir = temp_dir("init");
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd.current_dir(&dir).arg("init").output().unwrap();
    assert!(out.status.success(), "first init must succeed: {}", combined(&out));
    let path = dir.join("oah.toml");
    let content = std::fs::read_to_string(&path).unwrap();
    for needle in [
        "provider = \"fake\"",
        "model = \"fake-1\"",
        "token_budget",
        "human_only",
        "# [mcp]",
    ] {
        assert!(content.contains(needle), "oah.toml missing '{needle}':\n{content}");
    }

    // The written file is working: `oah run` in this directory uses
    // the built-in demo and completes.
    std::fs::write(dir.join("README.md"), "# demo workspace\n").unwrap();
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .args(["run", "demo task"])
        .output()
        .unwrap();
    assert!(out.status.success(), "run with init config must succeed: {}", combined(&out));

    // Second init refuses to overwrite and leaves the file untouched.
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd.current_dir(&dir).arg("init").output().unwrap();
    assert!(!out.status.success(), "second init must fail");
    assert!(combined(&out).contains("already exists"), "output: {}", combined(&out));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn run_without_model_uses_builtin_demo() {
    let dir = temp_dir("demo-fallback");
    std::fs::write(dir.join("README.md"), "# demo workspace\n").unwrap();
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .args(["run", "demo task"])
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "demo fallback run must succeed; output:\n{text}");
    assert!(
        text.contains("no model configured — running the built-in demo (scripted fake provider, no model skill)"),
        "missing demo notice in:\n{text}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn single_model_flag_warns_and_runs() {
    let dir = temp_dir("single-model");
    std::fs::write(dir.join("README.md"), "# demo workspace\n").unwrap();
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .args(["run", "demo task", "--single-model"])
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "single-model demo run must succeed; output:\n{text}");
    assert!(text.contains("--single-model"), "missing warning in:\n{text}");
    assert!(text.contains("advisory-only"), "missing advisory note in:\n{text}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn orchestrate_per_role_pins_run_and_record_roles() {
    let dir = temp_dir("role-pins");
    std::fs::write(dir.join("README.md"), "# demo workspace\n").unwrap();
    std::fs::write(dir.join("contract.md"), CONTRACT_MD).unwrap();
    // Every pinned role gets a fresh fake provider over this
    // script, so each phase completes on its first step and the
    // verifier's text carries the PASS verdict. The verifier's
    // script needs two steps: the two-axis review runs the
    // Standards and Spec axes as two runs on the verifier role.
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"[{"text": "VERDICT: PASS — checked.", "tool_calls": [], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}, {"text": "VERDICT: PASS — checked.", "tool_calls": [], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}]"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("oah.toml"),
        "[orchestrator]\nplanner = \"fake:plan-model\"\nexecutor = \"fake:exec-model\"\nverifier = \"fake:ver-model\"\n",
    )
    .unwrap();
    let trace_out = dir.join("trace.json");

    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .args([
            "orchestrate",
            "Add a health endpoint",
            "--contract",
            "contract.md",
            "--provider",
            "fake",
            "--script",
        ])
        .arg(&script)
        .args(["--trace-out"])
        .arg(&trace_out)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(out.status.success(), "pinned orchestrate should ship; output:\n{text}");
    assert!(text.contains("planner fake/plan-model"), "roles line:\n{text}");
    assert!(text.contains("executor fake/exec-model"), "roles line:\n{text}");
    assert!(text.contains("verifier fake/ver-model"), "roles line:\n{text}");

    // The build trace names the executor's pinned model and
    // records the whole role assignment in meta.
    let trace_text = std::fs::read_to_string(&trace_out).unwrap();
    let trace: serde_json::Value = serde_json::from_str(&trace_text).unwrap();
    assert_eq!(trace["model"], "exec-model");
    assert_eq!(trace["meta"]["roles"]["planner"]["model"], "plan-model");
    assert_eq!(trace["meta"]["roles"]["executor"]["model"], "exec-model");
    assert_eq!(trace["meta"]["roles"]["verifier"]["model"], "ver-model");
    assert_eq!(trace["meta"]["roles"]["critic"], serde_json::Value::Null);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn orchestrate_unbuildable_role_model_fails_startup_naming_role() {
    let dir = temp_dir("role-bad");
    std::fs::write(dir.join("README.md"), "# demo workspace\n").unwrap();
    std::fs::write(dir.join("contract.md"), CONTRACT_MD).unwrap();
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"[{"text": "VERDICT: PASS — checked.", "tool_calls": [], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}]"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("oah.toml"),
        "[orchestrator]\nplanner = \"nope:plan-model\"\n",
    )
    .unwrap();

    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .args([
            "orchestrate",
            "Add a health endpoint",
            "--contract",
            "contract.md",
            "--provider",
            "fake",
            "--script",
        ])
        .arg(&script)
        .output()
        .unwrap();
    let text = combined(&out);
    assert!(!out.status.success(), "unbuildable role must fail; output:\n{text}");
    assert!(text.contains("planner"), "error must name the role:\n{text}");
    assert!(text.contains("nope"), "error must name the provider:\n{text}");
    std::fs::remove_dir_all(&dir).ok();
}

const SWARM_PLAN_JSON: &str = r#"{"tracks": [
  {"name": "alpha", "task": "do alpha", "owned_files": ["a.txt"], "done_criteria": "alpha done"},
  {"name": "beta", "task": "do beta", "owned_files": ["b.txt"], "done_criteria": "beta done"},
  {"name": "gamma", "task": "do gamma", "owned_files": ["c.txt"], "done_criteria": "gamma done"},
  {"name": "delta", "task": "do delta", "owned_files": ["d.txt"], "done_criteria": "delta done"}
], "verifiers": 1}"#;

/// Write the swarm fixtures (contract, plan, script) into `dir`
/// and return the script path. Script steps are consumed from
/// one shared fake-provider sequence: planner first, then the
/// four workers (identical steps, any order), then the verifier.
fn swarm_fixture(dir: &Path, script_steps: &str) -> PathBuf {
    std::fs::write(dir.join("README.md"), "# demo workspace\n").unwrap();
    std::fs::write(dir.join("contract.md"), CONTRACT_MD).unwrap();
    std::fs::write(dir.join("plan.json"), SWARM_PLAN_JSON).unwrap();
    let script = dir.join("script.json");
    std::fs::write(&script, script_steps).unwrap();
    script
}

fn swarm_command(dir: &Path, script: &Path, trace_out: &Path, extra: &[&str]) -> Output {
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, dir);
    // Pin the child's data dir explicitly. The platform default
    // differs per OS (Linux ~/.local/share, macOS ~/Library/
    // Application Support), and the delegation-log assertion in
    // the fan-out test needs one path that holds everywhere.
    // oah honors an absolute XDG_DATA_HOME on every platform
    // (src/paths.rs), so this is deterministic across OSes.
    cmd.env("XDG_DATA_HOME", dir.join("xdg-data"));
    let mut args: Vec<std::ffi::OsString> = vec![
        "orchestrate".into(),
        "Build the thing".into(),
        "--contract".into(),
        "contract.md".into(),
        "--swarm".into(),
        dir.join("plan.json").into(),
        "--provider".into(),
        "fake".into(),
        "--script".into(),
        script.into(),
        "--trace-out".into(),
        trace_out.into(),
    ];
    for a in extra {
        args.push((*a).into());
    }
    cmd.current_dir(dir).args(&args).output().unwrap()
}

/// Swarm fan-out, happy path: a 4-track plan executes all four
/// worker subagents, the verifier reviews them and passes, and
/// the run ships. The build trace nests worker + verifier spans
/// under `swarm/build`, and the delegation log records the
/// fan-out with its reason.
#[test]
fn swarm_fanout_runs_workers_and_verifier_and_ships() {
    let dir = temp_dir("swarm-ok");
    let worker = r#"{"text": "track implemented", "tool_calls": [], "input_tokens": 10, "output_tokens": 5}"#;
    let script = swarm_fixture(
        &dir,
        &format!(
            r#"[
              {{"text": "plan ready", "tool_calls": [], "input_tokens": 10, "output_tokens": 5}},
              {worker}, {worker}, {worker}, {worker},
              {{"text": "all tracks verified. VERDICT: PASS", "tool_calls": [], "input_tokens": 10, "output_tokens": 5}}
            ]"#
        ),
    );
    let trace_out = dir.join("trace.json");
    let out = swarm_command(&dir, &script, &trace_out, &[]);
    let text = combined(&out);
    assert!(out.status.success(), "swarm run should ship; output:\n{text}");
    assert!(
        text.contains("SHIP: all phase gates pass"),
        "run ships:\n{text}"
    );
    assert!(text.contains("swarm plan from"), "plan source logged:\n{text}");
    for track in ["alpha", "beta", "gamma", "delta"] {
        assert!(
            text.contains(&format!("swarm worker '{track}'")),
            "worker {track} reported:\n{text}"
        );
    }
    // Trace: swarm meta + nested spans.
    let trace: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&trace_out).unwrap()).unwrap();
    let stops = &trace["meta"]["swarm"]["worker_stops"];
    for track in ["alpha", "beta", "gamma", "delta"] {
        assert_eq!(stops[track], "completed", "worker {track} stop");
    }
    assert_eq!(trace["meta"]["swarm"]["verdicts"], serde_json::json!([true]));
    assert_eq!(trace["meta"]["swarm"]["budget_stop"], false);
    let build_span = trace["spans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "swarm/build")
        .expect("swarm/build span");
    let child_names: Vec<&str> = build_span["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(child_names.len(), 5, "4 workers + 1 verifier: {child_names:?}");
    for track in ["alpha", "beta", "gamma", "delta"] {
        assert!(
            child_names.contains(&format!("swarm/worker:{track}").as_str()),
            "worker span for {track}: {child_names:?}"
        );
    }
    assert!(child_names.contains(&"swarm/verifier:0"));
    // Delegation log: one entry per worker, with the fan-out reason.
    let log = std::fs::read_to_string(
        dir.join("xdg-data").join("oah").join("delegations.jsonl"),
    )
    .expect("delegation log written under the isolated data dir");
    let fanout: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("\"reason\":\"swarm fan-out\""))
        .collect();
    assert_eq!(fanout.len(), 4, "one delegation entry per worker: {log}");
    assert!(fanout.iter().all(|l| l.contains("\"outcome\":\"completed\"")));
    std::fs::remove_dir_all(&dir).ok();
}

/// A verifier BLOCK verdict blocks the Ship gate, like a critic
/// BLOCK in the single-executor flow.
#[test]
fn swarm_verifier_block_stops_the_ship_gate() {
    let dir = temp_dir("swarm-block");
    let worker = r#"{"text": "track implemented", "tool_calls": [], "input_tokens": 10, "output_tokens": 5}"#;
    let script = swarm_fixture(
        &dir,
        &format!(
            r#"[
              {{"text": "plan ready", "tool_calls": [], "input_tokens": 10, "output_tokens": 5}},
              {worker}, {worker}, {worker}, {worker},
              {{"text": "track gamma is wrong. VERDICT: BLOCK", "tool_calls": [], "input_tokens": 10, "output_tokens": 5}}
            ]"#
        ),
    );
    let trace_out = dir.join("trace.json");
    let out = swarm_command(&dir, &script, &trace_out, &[]);
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "BLOCK must exit 2:\n{text}");
    assert!(text.contains("NOT SHIPPED"), "ship gate holds:\n{text}");
    let trace: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&trace_out).unwrap()).unwrap();
    assert_eq!(trace["meta"]["swarm"]["verdicts"], serde_json::json!([false]));
    std::fs::remove_dir_all(&dir).ok();
}

/// A budget stop inside a worker child stops the whole swarm
/// honestly: no verification over partial work, exit 2, and the
/// stop recorded as a budget stop in the trace meta.
#[test]
fn swarm_child_budget_stop_propagates() {
    let dir = temp_dir("swarm-budget");
    // The planner's step stays under the 100-token run budget;
    // every worker step blows straight through it.
    let worker = r#"{"text": "expensive partial work", "tool_calls": [], "input_tokens": 500, "output_tokens": 5}"#;
    let script = swarm_fixture(
        &dir,
        &format!(
            r#"[
              {{"text": "plan ready", "tool_calls": [], "input_tokens": 10, "output_tokens": 5}},
              {worker}, {worker}, {worker}, {worker}
            ]"#
        ),
    );
    let trace_out = dir.join("trace.json");
    let out = swarm_command(&dir, &script, &trace_out, &["--budget-tokens", "100"]);
    let text = combined(&out);
    assert_eq!(out.status.code(), Some(2), "budget stop must exit 2:\n{text}");
    assert!(
        text.contains("budget stop"),
        "the stop is named as a budget stop:\n{text}"
    );
    assert!(text.contains("NOT SHIPPED"), "nothing ships:\n{text}");
    let trace: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&trace_out).unwrap()).unwrap();
    assert_eq!(trace["meta"]["swarm"]["budget_stop"], true);
    let stops = &trace["meta"]["swarm"]["worker_stops"];
    for track in ["alpha", "beta", "gamma", "delta"] {
        assert_eq!(stops[track], "token_budget", "worker {track} stop");
    }
    assert_eq!(
        trace["meta"]["swarm"]["verdicts"],
        serde_json::json!([]),
        "no verification over partial work"
    );
    std::fs::remove_dir_all(&dir).ok();
}
