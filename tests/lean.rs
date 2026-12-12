//! Lean-surface tests (lean.rs / scratchpad.rs): config
//! resolution for `[prompt]` / `[tools]` / `[context]`, and the
//! CLI wiring of `--lean` / `--bash-only` / `--scratchpad` on
//! `oah run`, all on the scripted fake provider — no real model
//! calls.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use open_agent_harness::config::{Config, ContextSection, PromptSection, ToolsSection};
use open_agent_harness::lean::PromptProfile;

fn oah_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oah"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("oah-lean-it-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Isolate the child from real config/credentials (same pattern
/// as tests/sessions.rs): HOME and the data dir pinned into the
/// fixture, every provider key removed.
fn clean_env(cmd: &mut Command, home: &Path) {
    cmd.env("HOME", home);
    cmd.env_remove("XDG_CONFIG_HOME");
    cmd.env("XDG_DATA_HOME", home.join("data"));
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
        "OAH_OAE_PATH",
    ] {
        cmd.env_remove(var);
    }
}

fn combined(out: &Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stdout).to_string();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

fn write_script(dir: &Path, steps_json: &str) -> PathBuf {
    let script = dir.join("script.json");
    std::fs::write(&script, steps_json).unwrap();
    script
}

fn run_oah(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(oah_bin());
    clean_env(&mut cmd, home);
    cmd.args(args).current_dir(cwd);
    cmd.output().expect("run oah")
}

// ---------------------------------------------------------------------
// Config resolution: defaults are the long-standing behaviour, and
// unknown values are hard errors (fail-closed), never silent.

#[test]
fn config_defaults_are_tier_aware_auto() {
    let cfg = Config::default();
    // Auto: frontier models lean, everything else standard.
    assert_eq!(
        cfg.prompt_profile_for("anthropic", "claude-opus-4-5").unwrap(),
        PromptProfile::Lean
    );
    assert_eq!(
        cfg.prompt_profile_for("anthropic", "claude-haiku-4-5").unwrap(),
        PromptProfile::Standard
    );
    assert_eq!(
        cfg.prompt_profile_for("custom", "unknown-model").unwrap(),
        PromptProfile::Standard
    );
    assert!(!cfg.bash_only().unwrap());
    assert!(!cfg.scratchpad_enabled());
    assert!(!cfg.self_manage_enabled());
}

#[test]
fn config_resolves_lean_and_bash_only() {
    let mut cfg = Config::default();
    cfg.prompt = Some(PromptSection {
        profile: Some("lean".to_string()),
    });
    cfg.tools = Some(ToolsSection {
        mode: Some("bash-only".to_string()),
    });
    cfg.context = Some(ContextSection {
        scratchpad: Some(true),
        tool_index: Some(true),
        self_manage: Some(true),
    });
    assert_eq!(cfg.prompt_profile_for("anthropic", "claude-haiku-4-5").unwrap(), PromptProfile::Lean);
    assert!(cfg.bash_only().unwrap());
    assert!(cfg.scratchpad_enabled());
    assert!(cfg.tool_index_enabled());
    assert!(cfg.self_manage_enabled());
}

#[test]
fn config_unknown_values_are_hard_errors() {
    let mut cfg = Config::default();
    cfg.prompt = Some(PromptSection {
        profile: Some("tiny".to_string()),
    });
    assert!(
        cfg.prompt_profile_setting().is_err(),
        "unknown profile must fail closed"
    );
    cfg.prompt = None;
    cfg.tools = Some(ToolsSection {
        mode: Some("some-tools".to_string()),
    });
    assert!(
        cfg.bash_only().is_err(),
        "unknown tools mode must fail closed"
    );
}

// ---------------------------------------------------------------------
// The size comparison the profiles promise, measured with the
// repo's own token estimator over what a request actually carries:
// system prompt + serialized tool definitions. The standard side
// here is still a floor — the bare registry plus this repo's own
// skills listing; a real setup adds project instructions, lessons
// and every external tool definition (skill, remember, diagram,
// code index, MCP) on top, while the lean + bash-only surface
// stays exactly what is measured here.

#[test]
fn lean_surface_measures_far_below_standard() {
    use open_agent_harness::agent::{Agent, AgentConfig};
    use open_agent_harness::tools::{AllowGate, ToolRegistry};
    use open_agent_harness::types::estimate_text_tokens;
    use std::sync::Arc;

    let registry = Arc::new(ToolRegistry::new(Arc::new(AllowGate)));
    let defs_tokens = |agent: &Agent| -> u64 {
        let offered = agent.offered_tool_names();
        let defs: Vec<_> = registry
            .defs()
            .into_iter()
            .filter(|d| offered.contains(&d.name))
            .collect();
        estimate_text_tokens(&serde_json::to_string(&defs).unwrap())
    };

    // The standard agent carries this repo's own real skills
    // listing in its prompt — the same assembly `setup` performs
    // for a project with skills (8 built-in skills ship in
    // ./skills). The listing is measured with the framing text
    // `agent.rs` wraps it in.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let catalog = open_agent_harness::skills::SkillCatalog::discover_all(&root, None, None);
    let listing = open_agent_harness::skills::SkillCatalog::listing(&catalog.skills);
    let standard_prompt_tokens = estimate_text_tokens(&format!(
        "Available skills. Each skill is a set of instructions for a kind of task. When a skill matches the task, load its full instructions with the `skill` tool before following it.\n\n{listing}"
    ));
    let mut standard_cfg = AgentConfig::default();
    if !catalog.skills.is_empty() {
        standard_cfg.skills_prompt = Some(listing);
    }
    let standard = Agent::new(
        Arc::new(open_agent_harness::providers::fake::FakeProvider::new(
            vec![],
        )),
        "fake-1",
        registry.clone(),
        standard_cfg,
    );
    let standard_defs = defs_tokens(&standard);

    let mut lean_cfg = AgentConfig::default();
    lean_cfg.prompt_profile = PromptProfile::Lean;
    lean_cfg.bash_only = true;
    lean_cfg.tool_allowlist = Some(vec!["bash".to_string()]);
    let lean = Agent::new(
        Arc::new(open_agent_harness::providers::fake::FakeProvider::new(
            vec![],
        )),
        "fake-1",
        registry.clone(),
        lean_cfg,
    );
    let lean_defs = defs_tokens(&lean);
    let lean_prompt_tokens = estimate_text_tokens(open_agent_harness::lean::LEAN_PROMPT);

    eprintln!(
        "standard surface: {} tools, ~{} def tokens + ~{} prompt tokens (this repo's skills listing); \
         lean+bash-only: 1 tool, ~{} def tokens + ~{} prompt tokens",
        standard.offered_tool_names().len(),
        standard_defs,
        standard_prompt_tokens,
        lean_defs,
        lean_prompt_tokens
    );
    assert_eq!(lean.offered_tool_names(), vec!["bash".to_string()]);
    assert!(
        lean_defs + lean_prompt_tokens < (standard_defs + standard_prompt_tokens) / 2,
        "lean surface ({} + {}) must be well under the standard surface ({} + {})",
        lean_defs,
        lean_prompt_tokens,
        standard_defs,
        standard_prompt_tokens
    );
}

// ---------------------------------------------------------------------
// CLI wiring on `oah run`.

#[test]
fn run_lean_bash_only_scratchpad_flags_wire_up() {
    let root = temp_dir("flags");
    let home = root.join("home");
    let work = root.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let session = work.join("s.jsonl");
    let pad = work.join("s.context.md");
    // The script works through the shell only: step 1 writes the
    // pad by shell redirection (the bash-only way to edit it),
    // step 2 finishes.
    let script = write_script(
        &work,
        &format!(
            r#"[
              {{"tool_calls": [{{"name": "bash", "input": {{"command": "printf 'note written through the shell' > {}"}}}}], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}},
              {{"text": "done", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}}
            ]"#,
            pad.display()
        ),
    );
    let out = run_oah(
        &home,
        &work,
        &[
            "run",
            "take notes",
            "--provider",
            "fake",
            "--script",
            script.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
            "--lean",
            "--bash-only",
            "--scratchpad",
        ],
    );
    let text = combined(&out);
    assert!(out.status.success(), "run should succeed:\n{text}");
    assert!(text.contains("prompt profile: lean"), "{text}");
    assert!(text.contains("tools: bash only"), "{text}");
    assert!(text.contains("scratchpad:"), "{text}");
    let sess = std::fs::read_to_string(&session).unwrap();
    assert!(
        sess.contains("note written through the shell") || pad.exists(),
        "{sess}"
    );
    assert_eq!(
        std::fs::read_to_string(&pad).unwrap(),
        "note written through the shell"
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn run_scratchpad_tool_writes_and_resume_finds_the_notes() {
    let root = temp_dir("resume");
    let home = root.join("home");
    let work = root.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let session = work.join("s.jsonl");
    let pad = work.join("s.context.md");
    let script = write_script(
        &work,
        r#"[
          {"tool_calls": [{"name": "scratchpad", "input": {"action": "write", "content": "RESUME-MARKER: halfway through the refactor"}}], "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001},
          {"text": "paused", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}
        ]"#,
    );
    let out = run_oah(
        &home,
        &work,
        &[
            "run",
            "refactor",
            "--provider",
            "fake",
            "--script",
            script.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
            "--scratchpad",
        ],
    );
    let text = combined(&out);
    assert!(out.status.success(), "first run should succeed:\n{text}");
    assert_eq!(
        std::fs::read_to_string(&pad).unwrap(),
        "RESUME-MARKER: halfway through the refactor"
    );

    // Resume the same session: the run attaches to the same pad
    // file (its path derives from the session path) and completes
    // with the notes still on disk, untouched by the resume.
    let script2 = write_script(
        &work,
        r#"[{"text": "finished", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}]"#,
    );
    let out = run_oah(
        &home,
        &work,
        &[
            "run",
            "continue the refactor",
            "--resume",
            session.to_str().unwrap(),
            "--provider",
            "fake",
            "--script",
            script2.to_str().unwrap(),
            "--scratchpad",
        ],
    );
    let text = combined(&out);
    assert!(out.status.success(), "resume should succeed:\n{text}");
    assert!(text.contains("resumed"), "{text}");
    assert_eq!(
        std::fs::read_to_string(&pad).unwrap(),
        "RESUME-MARKER: halfway through the refactor",
        "the pad survives the resume byte for byte"
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn run_without_flags_has_no_lean_notices_and_no_pad() {
    // The control case: default behaviour is unchanged — no lean
    // notices, and no scratchpad file appears beside the session.
    let root = temp_dir("control");
    let home = root.join("home");
    let work = root.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let session = work.join("s.jsonl");
    let script = write_script(
        &work,
        r#"[{"text": "hello", "input_tokens": 10, "output_tokens": 5, "cost_usd": 0.001}]"#,
    );
    let out = run_oah(
        &home,
        &work,
        &[
            "run",
            "say hello",
            "--provider",
            "fake",
            "--script",
            script.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
        ],
    );
    let text = combined(&out);
    assert!(out.status.success(), "run should succeed:\n{text}");
    assert!(!text.contains("prompt profile: lean"), "{text}");
    assert!(!text.contains("tools: bash only"), "{text}");
    assert!(!text.contains("scratchpad:"), "{text}");
    assert!(
        !work.join("s.context.md").exists(),
        "no pad without the flag"
    );
    std::fs::remove_dir_all(&root).ok();
}
