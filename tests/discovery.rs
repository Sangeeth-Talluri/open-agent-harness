//! Integration tests for ecosystem discovery + import.
//!
//! The end-to-end claim under test: an MCP server configured for
//! another tool (here, a Claude Code-style `~/.claude.json`) can be
//! discovered, imported into `oah.toml` without copying its
//! secret env value, and then driven through oah's normal MCP
//! client path. The "server" is the in-repo `mcp_stub` example
//! binary standing in for the real filesystem server, exactly as
//! in tests/mcp.rs — offline, no network, no real servers.

use open_agent_harness::config::Config;
use open_agent_harness::discover::{self, ImportStatus};
use open_agent_harness::tools::{McpClient, Tool, ToolContext};
use serde_json::json;
use std::path::PathBuf;

fn stub_path() -> PathBuf {
    if let Some(p) = option_env!("CARGO_BIN_EXE_mcp_stub") {
        return PathBuf::from(p);
    }
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("target");
    p.push("debug");
    p.push("examples");
    p.push("mcp_stub");
    p
}

fn oah_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oah"))
}

fn tmp_pair() -> (PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("oah-discovery-it-{}", uuid::Uuid::new_v4()));
    let home = base.join("home");
    let project = base.join("project");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    (home, project)
}

/// Plant a Claude-style config whose "filesystem" server is the
/// stub binary, with one plain env value and one secret.
fn plant_claude_config(home: &std::path::Path) {
    let cfg = json!({
        "mcpServers": {
            "filesystem": {
                "command": stub_path().to_string_lossy(),
                "args": [],
                "env": {
                    "STUB_MODE": "test",
                    "FS_API_TOKEN": "ghp_1234567890abcdefghij1234567890"
                }
            }
        }
    });
    std::fs::write(home.join(".claude.json"), cfg.to_string()).unwrap();
}

#[tokio::test]
async fn imported_server_works_through_the_normal_mcp_path() {
    let (home, project) = tmp_pair();
    plant_claude_config(&home);

    // Discover: the server is found, sourced from Claude Code.
    let report = discover::scan(&home, &project);
    assert_eq!(report.servers.len(), 1, "{:?}", report.warnings);
    assert_eq!(report.servers[0].name, "filesystem");
    assert_eq!(report.servers[0].source, "claude");

    // Import: appended to ./oah.toml; the secret is NOT copied.
    let outcomes = discover::import_servers(&project, &report.servers).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, ImportStatus::Imported);
    let toml_text = std::fs::read_to_string(project.join("oah.toml")).unwrap();
    assert!(
        !toml_text.contains("ghp_1234567890"),
        "the secret literal must never land in oah.toml:\n{toml_text}"
    );
    assert!(toml_text.contains("${FS_API_TOKEN}"), "{toml_text}");
    assert!(
        outcomes[0].notes.iter().any(|n| n.contains("secret")),
        "{:?}",
        outcomes[0].notes
    );

    // The imported config parses as a normal oah config…
    let cfg: Config = toml::from_str(&toml_text).unwrap();
    assert_eq!(cfg.mcp.servers.len(), 1);
    let server_cfg = cfg.mcp.servers[0].clone();
    assert_eq!(server_cfg.env.get("STUB_MODE").map(|s| s.as_str()), Some("test"));
    assert_eq!(
        server_cfg.env.get("FS_API_TOKEN").map(|s| s.as_str()),
        Some("${FS_API_TOKEN}")
    );

    // …and drives the real MCP client: spawn, discover, call.
    // The ${FS_API_TOKEN} reference expands from the environment
    // at spawn (the stub ignores env; the expansion path is what
    // connect_stdio runs for every server).
    std::env::set_var("FS_API_TOKEN", "from-the-environment");
    let client = McpClient::spawn(server_cfg).await.unwrap();
    let tools = client.discover().await.unwrap();
    let names: Vec<String> = tools.iter().map(|t| t.def().name).collect();
    assert_eq!(names, vec!["echo", "reverse", "picture"]);
    let echo = tools.iter().find(|t| t.def().name == "echo").unwrap();
    let ctx = ToolContext {
        cwd: project.clone(),
        bash_timeout_secs: 5,
        checkpoints: None,
        sandbox: open_agent_harness::sandbox::SandboxPolicy::off(),
    };
    let out = echo.run(&ctx, &json!({"text": "imported and working"})).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("echo: imported and working"), "{}", out.content);
    std::env::remove_var("FS_API_TOKEN");
    std::fs::remove_dir_all(home.parent().unwrap()).ok();
}

#[test]
fn discover_cli_reports_and_imports() {
    let (home, project) = tmp_pair();
    plant_claude_config(&home);
    let data_dir = home.join("data");
    let out = std::process::Command::new(oah_bin())
        .args(["discover", "--import"])
        .current_dir(&project)
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout: {stdout}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("filesystem"), "{stdout}");
    assert!(stdout.contains("imported"), "{stdout}");
    // Env values are never printed — the secret appears nowhere.
    assert!(!stdout.contains("ghp_1234567890"), "{stdout}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("ghp_1234567890"), "{stderr}");
    // The import landed in ./oah.toml and parses.
    let cfg: Config =
        toml::from_str(&std::fs::read_to_string(project.join("oah.toml")).unwrap()).unwrap();
    assert_eq!(cfg.mcp.servers.len(), 1);
    // The discovery was recorded in the Agent Graph (under the
    // isolated XDG data dir).
    let graph = open_agent_harness::graph::Graph::open_at(&data_dir.join("oah").join("graph"))
        .unwrap();
    assert!(
        graph.node("discovery:mcp_server:claude:filesystem").is_some(),
        "graph nodes: {:?}",
        graph.nodes().iter().map(|n| n.id.clone()).collect::<Vec<_>>()
    );
    // A second run imports nothing new (dedupe by name).
    let out = std::process::Command::new(oah_bin())
        .args(["discover", "--import"])
        .current_dir(&project)
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("skipped (already configured)"), "{stdout}");
    std::fs::remove_dir_all(home.parent().unwrap()).ok();
}

/// Run `oah <args>` in `dir` against the isolated home; returns
/// (success, stdout, stderr).
fn run_oah(home: &PathBuf, dir: &PathBuf, args: &[&str]) -> (bool, String, String) {
    let out = std::process::Command::new(oah_bin())
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

/// Plant a ~/.claude.json in the real shapes Claude Code writes:
/// a top-level stdio stub, a top-level server disabled in its
/// source, and per-project stubs for two different projects.
fn plant_claude_config_full(home: &PathBuf, proj_a: &PathBuf, proj_b: &PathBuf) {
    let stub = stub_path().to_string_lossy().to_string();
    let cfg = json!({
        "mcpServers": {
            "global-stub": {"type": "stdio", "command": stub, "args": [], "env": {}},
            "off-stub": {"type": "stdio", "command": stub, "args": [], "disabled": true}
        },
        "projects": {
            proj_a.to_string_lossy(): {
                "mcpServers": {"proj-a-stub": {"command": stub, "args": []}}
            },
            proj_b.to_string_lossy(): {
                "mcpServers": {"proj-b-stub": {"command": stub, "args": []}}
            }
        }
    });
    std::fs::write(home.join(".claude.json"), cfg.to_string()).unwrap();
}

#[test]
fn run_auto_discovers_claude_servers_without_any_import() {
    let (home, project) = tmp_pair();
    let other = home.parent().unwrap().join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    plant_claude_config_full(&home, &project, &other);

    // Standing in `project`: the global stub and this project's
    // stub are picked up automatically at run setup — no
    // `oah discover --import`, no oah.toml at all.
    let (ok, _stdout, stderr) = run_oah(&home, &project, &["run", "hello"]);
    assert!(ok, "{stderr}");
    assert!(stderr.contains("auto-discovered 'global-stub'"), "{stderr}");
    assert!(stderr.contains("registered 3 tools from 'global-stub'"), "{stderr}");
    assert!(stderr.contains("auto-discovered 'proj-a-stub'"), "{stderr}");
    assert!(stderr.contains("registered 3 tools from 'proj-a-stub'"), "{stderr}");
    // The other project's server is NOT picked up here…
    assert!(!stderr.contains("proj-b-stub"), "{stderr}");
    // …and the disabled server is never loaded, only reported.
    assert!(!stderr.contains("registered 3 tools from 'off-stub'"), "{stderr}");
    assert!(stderr.contains("'off-stub'"), "{stderr}");
    assert!(stderr.contains("disabled"), "{stderr}");
    // Pickup is in-memory only: no oah.toml was written.
    assert!(!project.join("oah.toml").exists());

    // Standing in the other project: its own stub applies, the
    // first project's does not.
    let (ok, _stdout, stderr) = run_oah(&home, &other, &["run", "hello"]);
    assert!(ok, "{stderr}");
    assert!(stderr.contains("registered 3 tools from 'proj-b-stub'"), "{stderr}");
    assert!(!stderr.contains("proj-a-stub"), "{stderr}");
    std::fs::remove_dir_all(home.parent().unwrap()).ok();
}

#[test]
fn run_auto_discovery_opt_out_and_configured_wins() {
    let (home, project) = tmp_pair();
    let other = home.parent().unwrap().join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    plant_claude_config_full(&home, &project, &other);

    // Opt out: nothing is picked up.
    std::fs::write(project.join("oah.toml"), "[mcp]\nauto_discover = false\n").unwrap();
    let (ok, _stdout, stderr) = run_oah(&home, &project, &["run", "hello"]);
    assert!(ok, "{stderr}");
    assert!(!stderr.contains("auto-discovered"), "{stderr}");
    assert!(!stderr.contains("registered 3 tools"), "{stderr}");

    // Configured wins: a server defined in oah.toml under the
    // same name as a discovered one loads once, from oah.toml,
    // and is not also auto-discovered.
    std::fs::write(
        project.join("oah.toml"),
        format!(
            "[[mcp.servers]]\nname = \"global-stub\"\ncommand = \"{}\"\n",
            stub_path().to_string_lossy()
        ),
    )
    .unwrap();
    let (ok, _stdout, stderr) = run_oah(&home, &project, &["run", "hello"]);
    assert!(ok, "{stderr}");
    assert_eq!(
        stderr.matches("registered 3 tools from 'global-stub'").count(),
        1,
        "{stderr}"
    );
    assert!(!stderr.contains("auto-discovered 'global-stub'"), "{stderr}");
    std::fs::remove_dir_all(home.parent().unwrap()).ok();
}

#[test]
fn import_never_leaks_another_projects_servers() {
    let (home, project) = tmp_pair();
    let other = home.parent().unwrap().join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    plant_claude_config_full(&home, &project, &other);

    let (ok, stdout, stderr) = run_oah(&home, &project, &["discover", "--import"]);
    assert!(ok, "{stdout}\n{stderr}");
    // The other project's server is reported skipped, with the
    // reason, and is absent from this project's oah.toml.
    assert!(stdout.contains("proj-b-stub"), "{stdout}");
    assert!(stdout.contains("belongs to project"), "{stdout}");
    let toml_text = std::fs::read_to_string(project.join("oah.toml")).unwrap();
    assert!(toml_text.contains("proj-a-stub"), "{toml_text}");
    assert!(toml_text.contains("global-stub"), "{toml_text}");
    assert!(!toml_text.contains("proj-b-stub"), "{toml_text}");
    // The disabled server is not imported either.
    assert!(!toml_text.contains("off-stub"), "{toml_text}");
    std::fs::remove_dir_all(home.parent().unwrap()).ok();
}

#[test]
fn malformed_claude_config_warns_and_everything_continues() {
    let (home, project) = tmp_pair();
    std::fs::write(home.join(".claude.json"), "{ this is not json").unwrap();
    let (ok, _stdout, stderr) = run_oah(&home, &project, &["discover"]);
    assert!(ok, "{stderr}");
    assert!(stderr.contains("not valid JSON"), "{stderr}");
    // A run is not failed by the broken file either.
    let (ok, _stdout, stderr) = run_oah(&home, &project, &["run", "hello"]);
    assert!(ok, "{stderr}");
    assert!(stderr.contains("not valid JSON"), "{stderr}");
    std::fs::remove_dir_all(home.parent().unwrap()).ok();
}

#[test]
fn init_template_documents_the_real_mcp_shape() {
    let (home, project) = tmp_pair();
    let (ok, _stdout, stderr) = run_oah(&home, &project, &["init"]);
    assert!(ok, "{stderr}");
    let text = std::fs::read_to_string(project.join("oah.toml")).unwrap();
    assert!(text.contains("[[mcp.servers]]"), "{text}");
    assert!(text.contains("auto_discover"), "{text}");
    assert!(
        !text.contains("# [mcp]\n# command"),
        "the legacy [mcp] command/args shape must not be documented: {text}"
    );
    // And the generated file parses as a normal config.
    let cfg: Config = toml::from_str(&text).unwrap();
    assert!(cfg.mcp.servers.is_empty());
    std::fs::remove_dir_all(home.parent().unwrap()).ok();
}

#[test]
fn learn_cli_on_empty_store_is_honest() {
    let (home, _project) = tmp_pair();
    let out = std::process::Command::new(oah_bin())
        .args(["learn", "--candidates"])
        .env("HOME", &home)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains("Established lessons"), "{stdout}");
    assert!(stdout.contains("(none"), "{stdout}");
    std::fs::remove_dir_all(home.parent().unwrap()).ok();
}
