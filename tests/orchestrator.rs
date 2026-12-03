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
    // one-step script, so each phase completes on its first step
    // and the verifier's text carries the PASS verdict.
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"[{"text": "VERDICT: PASS — checked.", "tool_calls": [], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}]"#,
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
