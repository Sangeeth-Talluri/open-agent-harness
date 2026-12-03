//! Integration tests for the auto-decision layer (model router):
//! `oah route` as a dry run, and a router-mode `oah run` on the
//! scripted fake provider picking from a two-model pool.
//!
//! No real model calls, no API keys: the child `oah` processes run
//! with an isolated HOME and all known credential env vars removed.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn oah_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oah"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("oah-router-{tag}-{}", uuid::Uuid::new_v4()));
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

#[test]
fn route_command_prints_classification_ranking_and_pick() {
    let dir = temp_dir("route");
    std::fs::write(
        dir.join("oah.toml"),
        "[models]\nmode = \"router\"\ncandidates = [\"anthropic:claude-opus-4-5\", \"anthropic:claude-haiku-4-5\"]\n",
    )
    .unwrap();
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .args(["route", "Fix the bug in src/main.rs and make the tests pass"])
        .output()
        .unwrap();
    assert!(out.status.success(), "route failed: {}", combined(&out));
    let text = combined(&out);
    assert!(text.contains("class: code"), "output: {text}");
    // Ranked candidates show fit and price from the catalogue.
    assert!(text.contains("claude-opus-4-5"), "output: {text}");
    assert!(text.contains("fit frontier"), "output: {text}");
    assert!(text.contains("pick: anthropic/claude-opus-4-5"), "output: {text}");
    assert!(text.contains("reason:"), "output: {text}");
}

#[test]
fn route_without_a_pool_is_a_clear_error() {
    let dir = temp_dir("route-empty");
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .args(["route", "anything"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "output: {}", combined(&out));
    assert!(combined(&out).contains("no candidate pool configured"));
}

#[test]
fn router_mode_run_without_any_named_provider_uses_the_pool() {
    // Regression (first live router run, 2026-12-03): with
    // mode = "router" and candidates set, but NO provider named
    // anywhere (no CLI flag, no top-level field, no [models]
    // primary), setup used to fall back to the hard-coded default
    // provider and demand ITS credential ("no credential found for
    // provider 'anthropic'") before the router could route. The
    // session provider/model must seed from the pool instead.
    let dir = temp_dir("run-named-none");
    std::fs::write(
        dir.join("oah.toml"),
        "[models]\nmode = \"router\"\ncandidates = [\"fake:fake-1\"]\n",
    )
    .unwrap();
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"[{"text":"seeded answer","input_tokens":10,"output_tokens":5}]"#,
    )
    .unwrap();
    let trace = dir.join("trace.json");
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .args([
            "run",
            "--script",
            script.to_str().unwrap(),
            "--trace-out",
            trace.to_str().unwrap(),
            "Say hello",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "run failed: {}", combined(&out));
    let text = combined(&out);
    assert!(
        text.contains("router: auto-picked fake/fake-1"),
        "output: {text}"
    );
    assert!(text.contains("seeded answer"), "output: {text}");
    let trace_text = std::fs::read_to_string(&trace).unwrap();
    assert!(trace_text.contains("model_decisions"), "trace: {trace_text}");
}

#[test]
fn router_mode_run_picks_and_records_the_decision() {
    let dir = temp_dir("run");
    // Two fake-provider candidates whose NAMES carry catalogue
    // tiers: the quick task must land on the fast one. The top-level
    // fake provider/model mirror `oah init`'s out-of-box config.
    std::fs::write(
        dir.join("oah.toml"),
        "provider = \"fake\"\nmodel = \"fake-1\"\n\n[models]\nmode = \"router\"\ncandidates = [\"fake:claude-opus-4-5\", \"fake:claude-haiku-4-5\"]\n",
    )
    .unwrap();
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"[{"text":"routed answer","input_tokens":10,"output_tokens":5}]"#,
    )
    .unwrap();
    let trace = dir.join("trace.json");
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, &dir);
    let out = cmd
        .current_dir(&dir)
        .args([
            "run",
            "--script",
            script.to_str().unwrap(),
            "--trace-out",
            trace.to_str().unwrap(),
            "Summarize this in one line",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "run failed: {}", combined(&out));
    let text = combined(&out);
    // The user is told, in one line, what was auto-picked and why.
    assert!(
        text.contains("router: auto-picked fake/claude-haiku-4-5"),
        "output: {text}"
    );
    assert!(text.contains("routed answer"), "output: {text}");
    // The decision is in the trace meta, visible to evals.
    let trace_text = std::fs::read_to_string(&trace).unwrap();
    assert!(trace_text.contains("model_decisions"), "trace: {trace_text}");
    assert!(trace_text.contains("claude-haiku-4-5"), "trace: {trace_text}");
    assert!(trace_text.contains("\"task_class\": \"quick\"") || trace_text.contains("\"task_class\":\"quick\""), "trace: {trace_text}");
}
