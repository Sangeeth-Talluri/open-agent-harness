//! Ecosystem discovery: find the MCP servers, skills, and
//! instruction files the user already has on this machine — in
//! other tools' configs — and (on request) import the MCP servers
//! into `oah.toml`.
//!
//! Sources scanned (see `docs/DISCOVERY.md` for the full list):
//!
//! - `~/.claude.json` — Claude Code: top-level `mcpServers` plus
//!   each project's `mcpServers` under `projects`.
//! - `./.mcp.json` — the project MCP file Claude Code reads.
//! - `./.vscode/mcp.json` — VS Code / GitHub Copilot: servers under
//!   `servers` (current) or `mcpServers` (older files).
//! - `~/.codex/config.toml` — Codex: `[mcp_servers.<name>]` tables.
//! - `~/.cursor/mcp.json` — Cursor: `mcpServers`, Claude-shaped.
//!
//! Entries a source marks disabled (`"disabled": true` in JSON
//! configs, `enabled = false` in Codex, or a name listed in a
//! Claude project's `disabledMcpServers`) are skipped with a
//! warning — a server its owner turned off is never imported or
//! loaded. Per-project servers from `~/.claude.json` carry their
//! project path and only ever apply to that project (see
//! [`DiscoveredServer::applies_to`]): the scan reports them all,
//! but import and the automatic pickup at run setup filter by the
//! current project.
//!
//! Safety rules, enforced here and documented in DISCOVERY.md:
//!
//! - A discovery *report* never prints env values — names only.
//! - Import never copies a value that looks like a secret, and
//!   never copies a `${VAR}` reference as a literal: references
//!   stay references (the MCP client expands `${VAR}` from the
//!   process environment when the server is spawned). When a value
//!   looks like a secret, the import writes `${KEY}` (a reference
//!   to a variable of the same name) and the report tells the user
//!   to set that variable — the literal stays in the source file,
//!   visible to its owner, and never lands in `oah.toml`.
//! - Import appends to `./oah.toml`; it never overwrites the file
//!   and never duplicates a server name already configured.

use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::tools::mcp::McpServerConfig;

// ---------------------------------------------------------------------------
// Discovered servers
// ---------------------------------------------------------------------------

/// How one env value from a source config may be carried into
/// `oah.toml` on import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvDisposition {
    /// A plain literal (a path, a URL, a simple word): safe to copy.
    CopyLiteral,
    /// A reference, not a value: the import writes `${name}` (or
    /// keeps the source's own `${...}` references verbatim), and the
    /// real value stays wherever the reference points — the process
    /// environment. `note` explains why, for the import report.
    NameRef { var: String, note: String },
}

/// One env entry of a discovered server, with its import
/// disposition decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvEntry {
    pub key: String,
    /// The value exactly as the source config states it (after
    /// `${env:VAR}` → `${VAR}` normalisation). Never printed by the
    /// discovery report; used only to build the imported TOML.
    pub raw_value: String,
    pub disposition: EnvDisposition,
}

impl EnvEntry {
    /// The value to write into `oah.toml` for this entry: the
    /// literal for `CopyLiteral`; for a name reference, the
    /// source's own reference text when it already is one,
    /// otherwise `${KEY}`.
    pub fn import_value(&self) -> String {
        match &self.disposition {
            EnvDisposition::CopyLiteral => self.raw_value.clone(),
            EnvDisposition::NameRef { var, .. } => {
                let refs = referenced_vars(&self.raw_value);
                if !refs.is_empty() && refs.iter().all(|r| !r.starts_with("input:")) {
                    // The source value is already pure reference(s)
                    // to environment variables: keep it as-is.
                    self.raw_value.clone()
                } else {
                    format!("${{{var}}}")
                }
            }
        }
    }
}

/// One MCP server found in another tool's config, normalised
/// towards oah's `[[mcp.servers]]` shape.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredServer {
    pub name: String,
    /// Short slug of the source (`claude`, `claude-project`,
    /// `project-mcp`, `copilot`, `codex`, `cursor`) — used in
    /// graph node ids, so it must stay stable.
    pub source: String,
    /// Human-readable source label for reports.
    pub source_label: String,
    /// The file the server was found in.
    pub source_path: PathBuf,
    /// For per-project servers (`claude-project` source): the
    /// project directory the server belongs to, exactly as keyed
    /// in `~/.claude.json`. `None` for global and project-file
    /// sources, which are already scoped by where their file
    /// lives. Used by [`DiscoveredServer::applies_to`] so one
    /// project's servers never leak into another.
    pub project: Option<PathBuf>,
    /// stdio transport.
    pub command: Option<String>,
    pub args: Vec<String>,
    /// HTTP transport.
    pub url: Option<String>,
    /// HTTP transport: env var holding the bearer token, when the
    /// source names one (Codex `bearer_token_env_var`, or an
    /// `Authorization: Bearer ${VAR}` header).
    pub bearer_env: Option<String>,
    pub env: Vec<EnvEntry>,
}

impl DiscoveredServer {
    pub fn is_http(&self) -> bool {
        self.url.is_some()
    }

    /// Does this server apply to a run started in `project_dir`?
    /// Global servers (top-level `~/.claude.json`, Codex, Cursor)
    /// and servers from files inside the project (`./.mcp.json`,
    /// `./.vscode/mcp.json`) always apply. A per-project server
    /// from `~/.claude.json` applies only to its own project —
    /// this is the filter that keeps one project's servers out of
    /// another project's `oah.toml` and runs.
    pub fn applies_to(&self, project_dir: &Path) -> bool {
        match &self.project {
            None => true,
            Some(p) => same_project(p, project_dir),
        }
    }

    /// The normalised `[[mcp.servers]]` config, with env values as
    /// they would be imported (references preserved, secrets
    /// replaced by references). This is what import writes and
    /// what the normal MCP path then runs.
    pub fn to_config(&self) -> McpServerConfig {
        let mut env = HashMap::new();
        for e in &self.env {
            env.insert(e.key.clone(), e.import_value());
        }
        McpServerConfig {
            name: self.name.clone(),
            command: self.command.clone(),
            args: self.args.clone(),
            env,
            url: self.url.clone(),
            bearer_env: self.bearer_env.clone(),
            timeout_secs: crate::tools::mcp::DEFAULT_TIMEOUT_SECS,
        }
    }
}

/// The result of one discovery scan.
#[derive(Debug, Clone, Default)]
pub struct ScanReport {
    pub servers: Vec<DiscoveredServer>,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// Env disposition
// ---------------------------------------------------------------------------

/// Normalise VS Code-style `${env:VAR}` references to the plain
/// `${VAR}` form oah's MCP client expands.
fn normalize_env_refs(value: &str) -> String {
    value.replace("${env:", "${")
}

/// Extract the variable names referenced as `${VAR}` in a value.
fn referenced_vars(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                out.push(after[..end].to_string());
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    out
}

/// Does this env entry's value look like a secret? Two signals:
/// the key's name (token / secret / password / auth / …), or the
/// value's shape (long, spaceless, mixed character classes, and
/// not a path or URL). Deliberately conservative in the safe
/// direction: a false positive costs the user one env var to set;
/// a false negative copies a credential into a second file.
pub fn looks_like_secret(key: &str, value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let k = key.to_ascii_uppercase();
    const KEY_HINTS: &[&str] = &[
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "APIKEY",
        "AUTH",
        "CREDENTIAL",
        "PRIVATE",
        "ACCESS_KEY",
    ];
    if KEY_HINTS.iter().any(|h| k.contains(h)) {
        return true;
    }
    if value.chars().count() < 24 || value.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    if value.starts_with('/') || value.starts_with("http://") || value.starts_with("https://") {
        return false;
    }
    let classes = [
        value.chars().any(|c| c.is_ascii_lowercase()),
        value.chars().any(|c| c.is_ascii_uppercase()),
        value.chars().any(|c| c.is_ascii_digit()),
        value.chars().any(|c| !c.is_alphanumeric()),
    ]
    .iter()
    .filter(|b| **b)
    .count();
    classes >= 3
}

/// Decide how one env entry may be imported.
pub fn env_disposition(key: &str, raw_value: &str) -> EnvEntry {
    let value = normalize_env_refs(raw_value);
    let refs = referenced_vars(&value);
    let disposition = if let Some(input) = refs.iter().find(|r| r.starts_with("input:")) {
        EnvDisposition::NameRef {
            var: key.to_string(),
            note: format!(
                "source value uses a VS Code input prompt ({input}), which oah cannot resolve; imported as a reference to ${key} — set it in your environment"
            ),
        }
    } else if let Some(first) = refs.first() {
        EnvDisposition::NameRef {
            var: first.clone(),
            note: format!(
                "source value is a reference to ${first}; kept as a reference, never copied as a literal"
            ),
        }
    } else if looks_like_secret(key, &value) {
        EnvDisposition::NameRef {
            var: key.to_string(),
            note: format!(
                "value looks like a secret; not copied — set {key} in your environment (the value stays in the source config)"
            ),
        }
    } else {
        EnvDisposition::CopyLiteral
    };
    EnvEntry {
        key: key.to_string(),
        raw_value: value,
        disposition,
    }
}

/// Are two paths the same project directory? Claude Code keys
/// `projects` by the absolute path it recorded, which may differ
/// from the caller's path by symlinks (e.g. macOS `/tmp` vs
/// `/private/tmp`) or a trailing separator — so compare
/// canonicalised forms when both sides resolve, and fall back to
/// the literal paths when they do not.
pub fn same_project(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// JSON-shaped sources (Claude, project .mcp.json, Copilot, Cursor)
// ---------------------------------------------------------------------------

fn json_str_array(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default()
}

/// Where a JSON server map came from: the slug and label every
/// entry inherits, the file it was read from, and — for
/// per-project maps — the project the entries belong to.
struct JsonMapSource<'a> {
    source: &'a str,
    source_label: &'a str,
    source_path: &'a Path,
    project: Option<PathBuf>,
}

/// One server entry from a JSON `mcpServers`/`servers` object.
/// Returns `None` (with a warning) for entries with neither a
/// command nor a URL — there is nothing to normalise — and for
/// entries the source marks `"disabled": true`: a server its
/// owner turned off is never imported or loaded.
fn server_from_json(
    name: &str,
    v: &Value,
    src: &JsonMapSource,
    warnings: &mut Vec<String>,
) -> Option<DiscoveredServer> {
    let source = src.source;
    let source_label = src.source_label;
    let source_path = src.source_path;
    let project = src.project.clone();
    if v.get("disabled").and_then(|d| d.as_bool()) == Some(true) {
        warnings.push(format!(
            "server '{name}' in {} is disabled in its source config, skipped",
            source_path.display()
        ));
        return None;
    }
    let command = v.get("command").and_then(|c| c.as_str()).map(|s| s.to_string());
    let url = v.get("url").and_then(|u| u.as_str()).map(|s| s.to_string());
    if command.is_none() && url.is_none() {
        warnings.push(format!(
            "server '{name}' in {} has neither a command nor a url, skipped",
            source_path.display()
        ));
        return None;
    }
    // Bearer token by env-var name: an explicit field (some tools)
    // or an `Authorization: Bearer ${VAR}` header. oah's HTTP
    // client carries no other headers, so anything else a source
    // config sets is reported by name — never silently dropped,
    // and a literal token value is never copied anywhere.
    let mut bearer_env = v
        .get("bearer_token_env_var")
        .and_then(|b| b.as_str())
        .map(|s| s.to_string());
    if let Some(headers) = v.get("headers").and_then(|h| h.as_object()) {
        for (k, hv) in headers {
            if k.eq_ignore_ascii_case("authorization") {
                if bearer_env.is_some() {
                    continue;
                }
                let hs = hv.as_str().map(normalize_env_refs);
                let bearer_var = hs.as_deref().and_then(|hs| {
                    let rest = hs.strip_prefix("Bearer ")?.trim();
                    let refs = referenced_vars(rest);
                    if refs.len() == 1 && rest == format!("${{{}}}", refs[0]) {
                        Some(refs[0].clone())
                    } else {
                        None
                    }
                });
                match bearer_var {
                    Some(var) => bearer_env = Some(var),
                    None => warnings.push(format!(
                        "server '{name}' in {} has an Authorization header oah cannot carry \
                         (only 'Bearer ${{VAR}}' is supported) — the value was not copied; \
                         set the token in an env var and reference it as Bearer ${{VAR}}",
                        source_path.display()
                    )),
                }
            } else {
                warnings.push(format!(
                    "server '{name}' in {} sets HTTP header '{k}', which oah cannot carry \
                     (only 'Authorization: Bearer ${{VAR}}' is supported) — imported without it",
                    source_path.display()
                ));
            }
        }
    }
    let mut env = Vec::new();
    if let Some(obj) = v.get("env").and_then(|e| e.as_object()) {
        for (k, val) in obj {
            let raw = match val.as_str() {
                Some(s) => s.to_string(),
                None => val.to_string(),
            };
            env.push(env_disposition(k, &raw));
        }
    }
    env.sort_by(|a, b| a.key.cmp(&b.key));
    Some(DiscoveredServer {
        name: name.to_string(),
        source: source.to_string(),
        source_label: source_label.to_string(),
        source_path: source_path.to_path_buf(),
        project,
        command,
        args: v.get("args").map(json_str_array).unwrap_or_default(),
        url,
        bearer_env,
        env,
    })
}

/// All servers in one JSON object of `name → entry` pairs.
/// `skip_names` (a Claude project's `disabledMcpServers`) are
/// skipped with a warning, like `"disabled": true` entries.
fn servers_from_json_map(
    map: &serde_json::Map<String, Value>,
    src: &JsonMapSource,
    skip_names: &[String],
    warnings: &mut Vec<String>,
    out: &mut Vec<DiscoveredServer>,
) {
    let mut names: Vec<&String> = map.keys().collect();
    names.sort();
    for name in names {
        if skip_names.iter().any(|n| n == name) {
            warnings.push(format!(
                "server '{name}' in {} is disabled in its source config, skipped",
                src.source_path.display()
            ));
            continue;
        }
        if let Some(s) = server_from_json(name, &map[name], src, warnings) {
            out.push(s);
        }
    }
}

fn read_json_file(path: &Path, warnings: &mut Vec<String>) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(v) => Some(v),
        Err(e) => {
            warnings.push(format!(
                "{} is not valid JSON, skipped: {e}",
                path.display()
            ));
            None
        }
    }
}

/// Claude Code's `~/.claude.json`: top-level `mcpServers`, plus
/// per-project `mcpServers` under `projects` (keyed by path).
fn scan_claude_json(path: &Path, report: &mut ScanReport) {
    let Some(v) = read_json_file(path, &mut report.warnings) else {
        return;
    };
    if let Some(map) = v.get("mcpServers").and_then(|m| m.as_object()) {
        servers_from_json_map(
            map,
            &JsonMapSource {
                source: "claude",
                source_label: "Claude Code (~/.claude.json)",
                source_path: path,
                project: None,
            },
            &[],
            &mut report.warnings,
            &mut report.servers,
        );
    }
    if let Some(projects) = v.get("projects").and_then(|p| p.as_object()) {
        let mut paths: Vec<&String> = projects.keys().collect();
        paths.sort();
        for proj in paths {
            if let Some(map) = projects[proj]
                .get("mcpServers")
                .and_then(|m| m.as_object())
            {
                if map.is_empty() {
                    continue;
                }
                // Claude Code also disables per project by name:
                // a `disabledMcpServers` list on the project entry.
                let disabled: Vec<String> = projects[proj]
                    .get("disabledMcpServers")
                    .map(json_str_array)
                    .unwrap_or_default();
                let label = format!("Claude Code project {proj} (~/.claude.json)");
                servers_from_json_map(
                    map,
                    &JsonMapSource {
                        source: "claude-project",
                        source_label: &label,
                        source_path: path,
                        project: Some(PathBuf::from(proj)),
                    },
                    &disabled,
                    &mut report.warnings,
                    &mut report.servers,
                );
            }
        }
    }
}

/// A standalone JSON file with a top-level server map under `key`
/// (`mcpServers`, or `servers` for VS Code).
fn scan_json_map_file(
    path: &Path,
    key: &str,
    source: &str,
    source_label: &str,
    report: &mut ScanReport,
) {
    let Some(v) = read_json_file(path, &mut report.warnings) else {
        return;
    };
    if let Some(map) = v.get(key).and_then(|m| m.as_object()) {
        servers_from_json_map(
            map,
            &JsonMapSource {
                source,
                source_label,
                source_path: path,
                project: None,
            },
            &[],
            &mut report.warnings,
            &mut report.servers,
        );
    }
}

// ---------------------------------------------------------------------------
// Codex TOML source
// ---------------------------------------------------------------------------

/// Codex's `~/.codex/config.toml`: `[mcp_servers.<name>]` tables
/// with `command` / `args` / `env` (stdio) or `url` +
/// `bearer_token_env_var` (HTTP).
fn scan_codex_toml(path: &Path, report: &mut ScanReport) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let value: toml::Value = match text.parse() {
        Ok(v) => v,
        Err(e) => {
            report.warnings.push(format!(
                "{} is not valid TOML, skipped: {e}",
                path.display()
            ));
            return;
        }
    };
    let Some(table) = value.get("mcp_servers").and_then(|t| t.as_table()) else {
        return;
    };
    let mut names: Vec<&String> = table.keys().collect();
    names.sort();
    for name in names {
        let entry = &table[name];
        if entry.get("enabled").and_then(|e| e.as_bool()) == Some(false) {
            report.warnings.push(format!(
                "codex server '{name}' in {} is disabled (enabled = false), skipped",
                path.display()
            ));
            continue;
        }
        let command = entry.get("command").and_then(|c| c.as_str()).map(|s| s.to_string());
        let url = entry.get("url").and_then(|u| u.as_str()).map(|s| s.to_string());
        if command.is_none() && url.is_none() {
            report.warnings.push(format!(
                "codex server '{name}' in {} has neither a command nor a url, skipped",
                path.display()
            ));
            continue;
        }
        let args = entry
            .get("args")
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let mut env = Vec::new();
        if let Some(env_table) = entry.get("env").and_then(|e| e.as_table()) {
            for (k, val) in env_table {
                let raw = match val.as_str() {
                    Some(s) => s.to_string(),
                    None => val.to_string(),
                };
                env.push(env_disposition(k, &raw));
            }
        }
        env.sort_by(|a, b| a.key.cmp(&b.key));
        report.servers.push(DiscoveredServer {
            name: name.clone(),
            source: "codex".to_string(),
            source_label: "Codex (~/.codex/config.toml)".to_string(),
            source_path: path.to_path_buf(),
            project: None,
            command,
            args,
            url,
            bearer_env: entry
                .get("bearer_token_env_var")
                .and_then(|b| b.as_str())
                .map(|s| s.to_string()),
            env,
        });
    }
}

// ---------------------------------------------------------------------------
// The scan
// ---------------------------------------------------------------------------

/// Scan every known source under `home` (the user's home dir) and
/// `cwd` (the project dir). Missing files are normal — most users
/// have only some of these tools — and never an error.
pub fn scan(home: &Path, cwd: &Path) -> ScanReport {
    let mut report = ScanReport::default();
    scan_claude_json(&home.join(".claude.json"), &mut report);
    scan_json_map_file(
        &cwd.join(".mcp.json"),
        "mcpServers",
        "project-mcp",
        "Project .mcp.json",
        &mut report,
    );
    // VS Code / Copilot: `servers` in current files, `mcpServers`
    // in older ones. Read the file once and try both keys.
    let vscode_path = cwd.join(".vscode").join("mcp.json");
    if let Some(v) = read_json_file(&vscode_path, &mut report.warnings) {
        for key in ["servers", "mcpServers"] {
            if let Some(map) = v.get(key).and_then(|m| m.as_object()) {
                servers_from_json_map(
                    map,
                    &JsonMapSource {
                        source: "copilot",
                        source_label: "VS Code / Copilot (.vscode/mcp.json)",
                        source_path: &vscode_path,
                        project: None,
                    },
                    &[],
                    &mut report.warnings,
                    &mut report.servers,
                );
            }
        }
    }
    scan_codex_toml(&home.join(".codex").join("config.toml"), &mut report);
    scan_json_map_file(
        &home.join(".cursor").join("mcp.json"),
        "mcpServers",
        "cursor",
        "Cursor (~/.cursor/mcp.json)",
        &mut report,
    );
    report
}

// ---------------------------------------------------------------------------
// Instruction files (AGENTS.md and friends)
// ---------------------------------------------------------------------------

/// Instruction files oah loads, in precedence order: the first one
/// present in the project dir wins.
pub const INSTRUCTION_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md", "GEMINI.md"];

/// System-prompt budget for the instructions section, in chars.
pub const INSTRUCTIONS_MAX_CHARS: usize = 8_000;

/// A loaded project instruction file.
#[derive(Debug, Clone, PartialEq)]
pub struct InstructionFile {
    /// File name (`AGENTS.md`, …), as loaded.
    pub name: String,
    pub path: PathBuf,
    pub text: String,
}

/// Which instruction files exist in `cwd`: (name, path) pairs in
/// precedence order — the first is the one that would be loaded.
pub fn instruction_candidates(cwd: &Path) -> Vec<(String, PathBuf)> {
    INSTRUCTION_FILES
        .iter()
        .map(|n| (n.to_string(), cwd.join(n)))
        .filter(|(_, p)| p.exists())
        .collect()
}

/// Load the winning instruction file for `cwd`, if any. An
/// unreadable winner is a warning on stderr and `None` — a broken
/// instructions file must never fail a run.
pub fn load_instructions(cwd: &Path) -> Option<InstructionFile> {
    for name in INSTRUCTION_FILES {
        let path = cwd.join(name);
        if path.exists() {
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    return Some(InstructionFile {
                        name: name.to_string(),
                        path,
                        text,
                    })
                }
                Err(e) => {
                    eprintln!(
                        "[oah] instructions: {} exists but could not be read: {e}",
                        path.display()
                    );
                    return None;
                }
            }
        }
    }
    None
}

/// One steering-file hygiene finding (see [`steering_hygiene`]).
#[derive(Debug, Clone, PartialEq)]
pub struct HygieneFinding {
    pub file: String,
    pub finding: String,
}

/// Hygiene report for the steering (instruction) files present in
/// `cwd`: size against the load budget, plus the sediment signals
/// from the retro / writing-for-agents review — stale layers
/// settle into steering files because adding feels safe and
/// removing feels risky, and every line of an always-loaded file
/// taxes every turn. Findings are advisory: they name the line or
/// the size; they never edit the file.
///
/// Signals:
/// - the file exceeds `INSTRUCTIONS_MAX_CHARS` — it is truncated
///   when loaded, so its tail is dead weight that still looks
///   authoritative;
/// - the same non-empty line appears 3+ times — sediment: the
///   rule was re-added instead of the original being found;
/// - a line over 300 chars — a paragraph doing a pointer's job;
///   steering files steer best as short rules and pointers.
pub fn steering_hygiene(cwd: &Path) -> Vec<HygieneFinding> {
    let mut out = Vec::new();
    for (name, path) in instruction_candidates(cwd) {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => continue,
        };
        let chars = text.chars().count();
        let lines: Vec<&str> = text.lines().collect();
        if chars > INSTRUCTIONS_MAX_CHARS {
            out.push(HygieneFinding {
                file: name.clone(),
                finding: format!(
                    "{chars} chars exceeds the {INSTRUCTIONS_MAX_CHARS}-char load budget: the file is truncated when loaded, so everything past the budget is sediment — move detail behind pointers and keep the steering rules",
                ),
            });
        }
        let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for line in &lines {
            let t = line.trim();
            if t.len() >= 12 {
                *counts.entry(t).or_insert(0) += 1;
            }
        }
        let mut repeated: Vec<(&&str, &usize)> =
            counts.iter().filter(|(_, n)| **n >= 3).collect();
        repeated.sort();
        for (line, n) in repeated {
            let preview: String = line.chars().take(72).collect();
            out.push(HygieneFinding {
                file: name.clone(),
                finding: format!(
                    "line repeated {n} times (sediment — keep one, delete the rest): \"{preview}\""
                ),
            });
        }
        for (i, line) in lines.iter().enumerate() {
            if line.chars().count() > 300 {
                out.push(HygieneFinding {
                    file: name.clone(),
                    finding: format!(
                        "line {} is {} chars — a paragraph in a steering file; shorten it to a rule or move the detail behind a pointer",
                        i + 1,
                        line.chars().count()
                    ),
                });
            }
        }
    }
    out
}

/// Render an instruction file as a clearly-delimited system-prompt
/// section, bounded to `INSTRUCTIONS_MAX_CHARS` with the truncation
/// marked (never silent).
pub fn instructions_section(file: &InstructionFile) -> String {
    let body = crate::tools::cap_result(&file.text, INSTRUCTIONS_MAX_CHARS);
    format!(
        "--- Project instructions ({}) ---\n{}\n--- End of project instructions ({}) ---",
        file.name, body, file.name
    )
}

// ---------------------------------------------------------------------------
// Import into ./oah.toml
// ---------------------------------------------------------------------------

/// What happened to one server during import.
#[derive(Debug, Clone, PartialEq)]
pub enum ImportStatus {
    Imported,
    /// A server with this name is already configured (in
    /// `oah.toml`, or imported earlier in the same run from another
    /// source — the first source wins).
    SkippedDuplicate,
}

/// The outcome of importing one discovered server.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportOutcome {
    pub name: String,
    pub source_label: String,
    pub status: ImportStatus,
    /// Human-readable notes (env references kept, secrets withheld).
    pub notes: Vec<String>,
}

/// Escape a string for a TOML basic string.
fn toml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Render one server as an `[[mcp.servers]]` TOML block (with its
/// env as a following `[mcp.servers.env]` table, the shape
/// `config.rs` already parses).
pub fn server_toml_block(server: &DiscoveredServer) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "\n# Imported by `oah discover --import` from {} ({})\n",
        server.source_label,
        server.source_path.display()
    ));
    out.push_str("[[mcp.servers]]\n");
    out.push_str(&format!("name = \"{}\"\n", toml_escape(&server.name)));
    if let Some(command) = &server.command {
        out.push_str(&format!("command = \"{}\"\n", toml_escape(command)));
        if !server.args.is_empty() {
            let args: Vec<String> = server
                .args
                .iter()
                .map(|a| format!("\"{}\"", toml_escape(a)))
                .collect();
            out.push_str(&format!("args = [{}]\n", args.join(", ")));
        }
    }
    if let Some(url) = &server.url {
        out.push_str(&format!("url = \"{}\"\n", toml_escape(url)));
    }
    if let Some(bearer) = &server.bearer_env {
        out.push_str(&format!("bearer_env = \"{}\"\n", toml_escape(bearer)));
    }
    if !server.env.is_empty() {
        out.push_str("\n[mcp.servers.env]\n");
        for e in &server.env {
            out.push_str(&format!(
                "{} = \"{}\"\n",
                e.key,
                toml_escape(&e.import_value())
            ));
        }
    }
    out
}

/// Append every not-yet-configured discovered server to
/// `<project_dir>/oah.toml` (created when absent). Existing
/// content is never modified. A malformed existing `oah.toml` is a
/// hard error — appending to a file oah cannot parse would hide
/// the breakage.
pub fn import_servers(
    project_dir: &Path,
    servers: &[DiscoveredServer],
) -> Result<Vec<ImportOutcome>> {
    let path = project_dir.join("oah.toml");
    let existing_text = if path.exists() {
        std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?
    } else {
        String::new()
    };
    let mut known: Vec<String> = Vec::new();
    if !existing_text.trim().is_empty() {
        let cfg: crate::config::Config = toml::from_str(&existing_text)
            .with_context(|| format!("parsing existing {} — fix it before importing", path.display()))?;
        known = cfg.mcp.servers.iter().map(|s| s.name.clone()).collect();
    }
    let mut outcomes = Vec::new();
    let mut to_append = String::new();
    for server in servers {
        if known.iter().any(|n| n == &server.name) {
            outcomes.push(ImportOutcome {
                name: server.name.clone(),
                source_label: server.source_label.clone(),
                status: ImportStatus::SkippedDuplicate,
                notes: vec!["a server with this name is already configured".to_string()],
            });
            continue;
        }
        let mut notes = Vec::new();
        for e in &server.env {
            if let EnvDisposition::NameRef { note, .. } = &e.disposition {
                notes.push(format!("env {}: {note}", e.key));
            }
        }
        if server.is_http() && server.bearer_env.is_none() && server.command.is_none() {
            // An HTTP server with no bearer env may still work
            // unauthenticated — import it, but say so.
            notes.push("HTTP server with no bearer token env var; imported as-is".to_string());
        }
        to_append.push_str(&server_toml_block(server));
        known.push(server.name.clone());
        outcomes.push(ImportOutcome {
            name: server.name.clone(),
            source_label: server.source_label.clone(),
            status: ImportStatus::Imported,
            notes,
        });
    }
    if !to_append.is_empty() {
        let mut text = existing_text;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&to_append);
        std::fs::write(&path, text)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(outcomes)
}

// ---------------------------------------------------------------------------
// Graph-recorded discoveries
// ---------------------------------------------------------------------------

/// One discovery to record in the Agent Graph: something the
/// harness found in its environment.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveryRecord {
    /// `mcp_server` | `skill` | `instruction_file`.
    pub kind: String,
    /// Source slug (see `DiscoveredServer::source`, skill origin
    /// slugs, or `project` for instruction files).
    pub source: String,
    /// The thing's name (server name, skill name, file name).
    pub name: String,
    /// Extra detail (source path, transport, …) for the node label.
    pub detail: String,
    /// True when this record is the result of an import.
    pub imported: bool,
}

impl DiscoveryRecord {
    /// The stable graph node id: re-discovering the same item from
    /// the same source updates this node instead of duplicating it.
    pub fn node_id(&self) -> String {
        format!("discovery:{}:{}:{}", self.kind, self.source, self.name)
    }
}

/// Record discoveries in the Agent Graph (default graph dir).
/// Best-effort by design at call sites; this function itself
/// returns the count recorded or the open error. `first_seen` is
/// preserved across re-discovery; `last_seen` and the session ref
/// always update.
pub fn record_discoveries(records: &[DiscoveryRecord], session_ref: &str) -> Result<usize> {
    let mut graph = crate::graph::Graph::open()?;
    record_discoveries_in(&mut graph, records, session_ref)
}

/// `record_discoveries` against an explicit graph (tests).
pub fn record_discoveries_in(
    graph: &mut crate::graph::Graph,
    records: &[DiscoveryRecord],
    session_ref: &str,
) -> Result<usize> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut count = 0;
    for rec in records {
        let id = rec.node_id();
        let first_seen = graph
            .node(&id)
            .and_then(|n| n.attrs.get("first_seen").and_then(|v| v.as_f64()))
            .unwrap_or(now);
        let node = crate::graph::Node::new(
            &id,
            crate::graph::NodeType::Discovery,
            format!("{} ({})", rec.name, rec.detail),
        )
        .with_attrs(serde_json::json!({
            "kind": "discovery",
            "discovery_kind": rec.kind,
            "source": rec.source,
            "name": rec.name,
            "detail": rec.detail,
            "imported": rec.imported,
            "session": session_ref,
            "first_seen": first_seen,
            "last_seen": now,
        }));
        graph.add_node(node)?;
        count += 1;
    }
    Ok(count)
}

/// Discovery records for a scan report (one per server found).
pub fn scan_records(report: &ScanReport) -> Vec<DiscoveryRecord> {
    report
        .servers
        .iter()
        .map(|s| DiscoveryRecord {
            kind: "mcp_server".to_string(),
            source: s.source.clone(),
            name: s.name.clone(),
            detail: format!(
                "{} — {}",
                s.source_label,
                if s.is_http() { "http" } else { "stdio" }
            ),
            imported: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("oah-discover-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn steering_hygiene_flags_size_sediment_and_long_lines() {
        let dir = tmp();
        // A clean, small steering file: no findings.
        write(&dir.join("AGENTS.md"), "# Rules\n\n- Be careful.\n- Run the tests.\n");
        assert!(steering_hygiene(&dir).is_empty());

        // Sediment: the same rule re-added three times, plus a
        // paragraph-length line.
        let mut text = String::from("# Rules\n\n");
        for _ in 0..3 {
            text.push_str("- Always run the full test suite before handoff.\n");
        }
        text.push_str(&format!("- {}\n", "x".repeat(320)));
        write(&dir.join("AGENTS.md"), &text);
        let findings = steering_hygiene(&dir);
        assert!(
            findings.iter().any(|f| f.finding.contains("repeated 3 times")),
            "{findings:?}"
        );
        assert!(
            findings.iter().any(|f| f.finding.contains("line 6 is 322 chars")),
            "{findings:?}"
        );

        // Oversize: past the load budget, the tail never loads.
        let big = format!("# Rules\n\n{}", "- rule\n".repeat(1500));
        write(&dir.join("AGENTS.md"), &big);
        let findings = steering_hygiene(&dir);
        assert!(
            findings.iter().any(|f| f.finding.contains("exceeds the")),
            "{findings:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parses_claude_json_top_level_and_projects() {
        let home = tmp();
        write(
            &home.join(".claude.json"),
            &json!({
                "mcpServers": {
                    "filesystem": {
                        "command": "npx",
                        "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
                        "env": {"HOME_DIR": "/tmp"}
                    }
                },
                "projects": {
                    "/work/alpha": {
                        "mcpServers": {
                            "db": {"command": "db-mcp", "args": []}
                        }
                    },
                    "/work/empty": {"mcpServers": {}}
                }
            })
            .to_string(),
        );
        let report = scan(&home, &home.join("no-such-project"));
        assert_eq!(report.servers.len(), 2, "{:?}", report.warnings);
        let fs = &report.servers[0];
        assert_eq!(fs.name, "filesystem");
        assert_eq!(fs.source, "claude");
        assert_eq!(fs.command.as_deref(), Some("npx"));
        assert_eq!(fs.args.len(), 3);
        let db = &report.servers[1];
        assert_eq!(db.name, "db");
        assert_eq!(db.source, "claude-project");
        assert!(db.source_label.contains("/work/alpha"));
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn disabled_servers_are_skipped_with_warnings() {
        let home = tmp();
        write(
            &home.join(".claude.json"),
            &json!({
                "mcpServers": {
                    "on": {"command": "run-me"},
                    "off": {"command": "run-me", "disabled": true}
                },
                "projects": {
                    "/work/alpha": {
                        "mcpServers": {
                            "kept": {"command": "run-me"},
                            "named-off": {"command": "run-me"}
                        },
                        "disabledMcpServers": ["named-off"]
                    }
                }
            })
            .to_string(),
        );
        let report = scan(&home, &home.join("no-such-project"));
        let names: Vec<&str> = report.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["on", "kept"], "{:?}", report.warnings);
        assert_eq!(
            report.warnings.iter().filter(|w| w.contains("disabled")).count(),
            2,
            "{:?}",
            report.warnings
        );
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn codex_disabled_servers_are_skipped() {
        let home = tmp();
        write(
            &home.join(".codex").join("config.toml"),
            r#"
[mcp_servers.on]
command = "run-me"

[mcp_servers.off]
command = "run-me"
enabled = false
"#,
        );
        let report = scan(&home, &home.join("nope"));
        assert_eq!(report.servers.len(), 1, "{:?}", report.warnings);
        assert_eq!(report.servers[0].name, "on");
        assert!(report.warnings.iter().any(|w| w.contains("disabled")));
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn per_project_servers_apply_only_to_their_project() {
        let home = tmp();
        let proj = tmp();
        let other = tmp();
        write(
            &home.join(".claude.json"),
            &json!({
                "mcpServers": {"global": {"command": "run-me"}},
                "projects": {
                    proj.to_string_lossy(): {"mcpServers": {"mine": {"command": "run-me"}}}
                }
            })
            .to_string(),
        );
        let report = scan(&home, &proj);
        let mine = report.servers.iter().find(|s| s.name == "mine").unwrap();
        assert_eq!(mine.source, "claude-project");
        assert!(mine.applies_to(&proj), "its own project");
        assert!(!mine.applies_to(&other), "not another project");
        let global = report.servers.iter().find(|s| s.name == "global").unwrap();
        assert!(global.applies_to(&proj) && global.applies_to(&other));
        // Symlinked spellings of the same directory still match.
        #[cfg(unix)]
        {
            let link = proj.join("self-link");
            std::os::unix::fs::symlink(&proj, &link).unwrap();
            assert!(mine.applies_to(&link));
        }
        std::fs::remove_dir_all(&home).ok();
        std::fs::remove_dir_all(&proj).ok();
        std::fs::remove_dir_all(&other).ok();
    }

    #[test]
    fn http_headers_are_carried_or_reported_never_dropped_silently() {
        let home = tmp();
        write(
            &home.join(".claude.json"),
            &json!({
                "mcpServers": {
                    "bearer": {
                        "type": "http",
                        "url": "https://mcp.example.com/mcp",
                        "headers": {"Authorization": "Bearer ${MY_TOKEN}"}
                    },
                    "custom": {
                        "type": "http",
                        "url": "https://mcp.example.com/mcp",
                        "headers": {"X-Api-Key": "some-literal-value"}
                    },
                    "literal": {
                        "type": "http",
                        "url": "https://mcp.example.com/mcp",
                        "headers": {"Authorization": "Bearer abcdefghij0123456789"}
                    }
                }
            })
            .to_string(),
        );
        let report = scan(&home, &home.join("nope"));
        let bearer = report.servers.iter().find(|s| s.name == "bearer").unwrap();
        assert_eq!(bearer.bearer_env.as_deref(), Some("MY_TOKEN"));
        // The custom header and the literal bearer are each
        // reported by name; neither value is copied anywhere.
        assert!(
            report.warnings.iter().any(|w| w.contains("'custom'") && w.contains("X-Api-Key")),
            "{:?}",
            report.warnings
        );
        assert!(
            report.warnings.iter().any(|w| w.contains("'literal'") && w.contains("Authorization")),
            "{:?}",
            report.warnings
        );
        assert!(
            !report.warnings.iter().any(|w| w.contains("some-literal-value") || w.contains("abcdefghij")),
            "header values must never be printed: {:?}",
            report.warnings
        );
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn parses_project_mcp_json_and_cursor() {
        let home = tmp();
        let proj = tmp();
        write(
            &proj.join(".mcp.json"),
            &json!({"mcpServers": {"local": {"command": "run-me"}}}).to_string(),
        );
        write(
            &home.join(".cursor").join("mcp.json"),
            &json!({"mcpServers": {"cur": {"url": "https://mcp.example.com/mcp"}}}).to_string(),
        );
        let report = scan(&home, &proj);
        assert_eq!(report.servers.len(), 2, "{:?}", report.warnings);
        assert!(report.servers.iter().any(|s| s.name == "local" && s.source == "project-mcp"));
        let cur = report.servers.iter().find(|s| s.name == "cur").unwrap();
        assert_eq!(cur.source, "cursor");
        assert!(cur.is_http());
        std::fs::remove_dir_all(&home).ok();
        std::fs::remove_dir_all(&proj).ok();
    }

    #[test]
    fn parses_vscode_servers_and_mcpservers_keys() {
        let home = tmp();
        let proj = tmp();
        write(
            &proj.join(".vscode").join("mcp.json"),
            &json!({
                "servers": {
                    "gh": {"type": "stdio", "command": "gh-mcp", "args": ["--stdio"],
                           "env": {"GH_TOKEN": "${env:GH_TOKEN}"}},
                    "web": {"type": "http", "url": "https://mcp.example.com/sse"}
                },
                "inputs": []
            })
            .to_string(),
        );
        let report = scan(&home, &proj);
        assert_eq!(report.servers.len(), 2, "{:?}", report.warnings);
        let gh = report.servers.iter().find(|s| s.name == "gh").unwrap();
        assert_eq!(gh.source, "copilot");
        // ${env:GH_TOKEN} normalised to ${GH_TOKEN} and kept a reference.
        assert_eq!(gh.env.len(), 1);
        assert_eq!(gh.env[0].import_value(), "${GH_TOKEN}");
        assert!(matches!(gh.env[0].disposition, EnvDisposition::NameRef { .. }));
        std::fs::remove_dir_all(&home).ok();
        std::fs::remove_dir_all(&proj).ok();

        // Older files use mcpServers instead of servers.
        let proj2 = tmp();
        write(
            &proj2.join(".vscode").join("mcp.json"),
            &json!({"mcpServers": {"old": {"command": "old-mcp"}}}).to_string(),
        );
        let report = scan(&home, &proj2);
        assert_eq!(report.servers.len(), 1);
        assert_eq!(report.servers[0].source, "copilot");
        std::fs::remove_dir_all(&proj2).ok();
    }

    #[test]
    fn parses_codex_toml() {
        let home = tmp();
        write(
            &home.join(".codex").join("config.toml"),
            r#"
[mcp_servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/data"]

[mcp_servers.filesystem.env]
ROOT = "/data"

[mcp_servers.remote]
url = "https://mcp.example.com/mcp"
bearer_token_env_var = "REMOTE_MCP_TOKEN"
"#,
        );
        let report = scan(&home, &home.join("nope"));
        assert_eq!(report.servers.len(), 2, "{:?}", report.warnings);
        let fs = report.servers.iter().find(|s| s.name == "filesystem").unwrap();
        assert_eq!(fs.source, "codex");
        assert_eq!(fs.command.as_deref(), Some("npx"));
        assert_eq!(fs.env.len(), 1);
        assert_eq!(fs.env[0].disposition, EnvDisposition::CopyLiteral);
        let remote = report.servers.iter().find(|s| s.name == "remote").unwrap();
        assert!(remote.is_http());
        assert_eq!(remote.bearer_env.as_deref(), Some("REMOTE_MCP_TOKEN"));
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn secret_values_are_never_copied() {
        // Key-name signal.
        let e = env_disposition("GITHUB_TOKEN", "ghp_1234567890abcdefghij");
        assert!(matches!(e.disposition, EnvDisposition::NameRef { .. }));
        assert_eq!(e.import_value(), "${GITHUB_TOKEN}");
        // Value-shape signal (innocuous key name, credential-shaped value).
        let e = env_disposition("SESSION", "aB3dF6hJ9kL2mN5pQ8rS1tV4wX7yZ0ab");
        assert!(matches!(e.disposition, EnvDisposition::NameRef { .. }), "{e:?}");
        // Plain values copy: paths, URLs, short words.
        assert_eq!(env_disposition("ROOT", "/data/files").disposition, EnvDisposition::CopyLiteral);
        assert_eq!(
            env_disposition("ENDPOINT", "https://api.example.com/v1?key=abc").disposition,
            EnvDisposition::CopyLiteral
        );
        assert_eq!(env_disposition("MODE", "test").disposition, EnvDisposition::CopyLiteral);
        // A ${VAR} reference stays a reference, verbatim.
        let e = env_disposition("KEY", "prefix-${MY_KEY}-suffix");
        assert_eq!(e.import_value(), "prefix-${MY_KEY}-suffix");
        // A VS Code input prompt cannot be resolved: name only.
        let e = env_disposition("KEY", "${input:apiKey}");
        assert!(matches!(e.disposition, EnvDisposition::NameRef { .. }));
        assert_eq!(e.import_value(), "${KEY}");
    }

    #[test]
    fn import_dedupes_and_appends() {
        let proj = tmp();
        write(
            &proj.join("oah.toml"),
            "[[mcp.servers]]\nname = \"existing\"\ncommand = \"old\"\n",
        );
        let mk = |name: &str, source: &str| DiscoveredServer {
            name: name.to_string(),
            source: source.to_string(),
            source_label: source.to_string(),
            source_path: proj.join("src.json"),
            project: None,
            command: Some("run-me".to_string()),
            args: vec!["--flag".to_string()],
            url: None,
            bearer_env: None,
            env: vec![env_disposition("MODE", "test")],
        };
        let servers = vec![mk("existing", "claude"), mk("fresh", "codex"), mk("fresh", "cursor")];
        let outcomes = import_servers(&proj, &servers).unwrap();
        assert_eq!(outcomes[0].status, ImportStatus::SkippedDuplicate);
        assert_eq!(outcomes[1].status, ImportStatus::Imported);
        assert_eq!(outcomes[2].status, ImportStatus::SkippedDuplicate, "first source wins within a run");
        // The file parses as oah config and holds both servers once.
        let text = std::fs::read_to_string(proj.join("oah.toml")).unwrap();
        let cfg: crate::config::Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.mcp.servers.len(), 2);
        assert!(cfg.mcp.servers.iter().any(|s| s.name == "fresh"));
        // A second import is a no-op (idempotent).
        let outcomes = import_servers(&proj, &servers).unwrap();
        assert!(outcomes.iter().all(|o| o.status == ImportStatus::SkippedDuplicate));
        std::fs::remove_dir_all(&proj).ok();
    }

    #[test]
    fn import_creates_oah_toml_when_absent() {
        let proj = tmp();
        let server = DiscoveredServer {
            name: "fs".to_string(),
            source: "claude".to_string(),
            source_label: "Claude Code".to_string(),
            source_path: proj.join(".claude.json"),
            project: None,
            command: Some("npx".to_string()),
            args: vec![],
            url: None,
            bearer_env: None,
            env: vec![],
        };
        let outcomes = import_servers(&proj, &[server]).unwrap();
        assert_eq!(outcomes[0].status, ImportStatus::Imported);
        let cfg: crate::config::Config =
            toml::from_str(&std::fs::read_to_string(proj.join("oah.toml")).unwrap()).unwrap();
        assert_eq!(cfg.mcp.servers.len(), 1);
        assert_eq!(cfg.mcp.servers[0].command.as_deref(), Some("npx"));
        std::fs::remove_dir_all(&proj).ok();
    }

    #[test]
    fn instructions_precedence_and_section() {
        let proj = tmp();
        write(&proj.join("GEMINI.md"), "gemini rules");
        write(&proj.join("CLAUDE.md"), "claude rules");
        let f = load_instructions(&proj).unwrap();
        assert_eq!(f.name, "CLAUDE.md");
        write(&proj.join("AGENTS.md"), "agents rules");
        let f = load_instructions(&proj).unwrap();
        assert_eq!(f.name, "AGENTS.md");
        assert_eq!(f.text, "agents rules");
        let section = instructions_section(&f);
        assert!(section.contains("--- Project instructions (AGENTS.md) ---"));
        assert!(section.contains("agents rules"));
        // Truncation is bounded and marked.
        let big = InstructionFile {
            name: "AGENTS.md".to_string(),
            path: proj.join("AGENTS.md"),
            text: "x".repeat(INSTRUCTIONS_MAX_CHARS + 500),
        };
        let section = instructions_section(&big);
        assert!(section.contains("truncated"), "{section:.200}");
        assert!(section.chars().count() < INSTRUCTIONS_MAX_CHARS + 300);
        std::fs::remove_dir_all(&proj).ok();
    }

    #[test]
    fn graph_discovery_recording_is_idempotent() {
        let dir = tmp();
        let mut graph = crate::graph::Graph::open_at(&dir).unwrap();
        let rec = DiscoveryRecord {
            kind: "mcp_server".to_string(),
            source: "claude".to_string(),
            name: "filesystem".to_string(),
            detail: "Claude Code — stdio".to_string(),
            imported: false,
        };
        record_discoveries_in(&mut graph, &[rec.clone()], "session-1").unwrap();
        let first_seen = graph.node(&rec.node_id()).unwrap().attrs["first_seen"].as_f64().unwrap();
        record_discoveries_in(&mut graph, &[rec.clone()], "session-2").unwrap();
        // One node, updated in place: session ref moved on,
        // first_seen preserved.
        let matches: Vec<_> = graph
            .nodes()
            .iter()
            .filter(|n| n.id == rec.node_id())
            .collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].node_type, crate::graph::NodeType::Discovery);
        assert_eq!(matches[0].attrs["session"], json!("session-2"));
        assert_eq!(matches[0].attrs["first_seen"].as_f64().unwrap(), first_seen);
        std::fs::remove_dir_all(&dir).ok();
    }
}
