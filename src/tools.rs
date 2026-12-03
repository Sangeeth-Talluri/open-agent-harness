//! The built-in tool set: bash, read, write, edit, grep, glob, ls.
//!
//! Every tool result is budget-capped before it goes back to the
//! model. Every call passes the human-only gate first: actions on the
//! configured human-only list (e.g. `git push`, `git merge`, `rm -rf`)
//! are never executed autonomously — they need an approval decision,
//! and in non-interactive mode the default decision is *deny*.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::types::ToolDef;

/// MCP client + `McpTool` (stdio JSON-RPC 2.0). See `mcp.rs`.
pub mod mcp;
/// Minimal stdio MCP server exposing the built-in tools. See
/// `mcp_server.rs`.
pub mod mcp_server;

pub use mcp::{McpClient, McpError, McpServerConfig, McpTool};

#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(s: impl Into<String>) -> Self {
        ToolOutput {
            content: s.into(),
            is_error: false,
        }
    }
    pub fn err(s: impl Into<String>) -> Self {
        ToolOutput {
            content: s.into(),
            is_error: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub bash_timeout_secs: u64,
}

impl Default for ToolContext {
    fn default() -> Self {
        ToolContext {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            bash_timeout_secs: 120,
        }
    }
}

/// Decision from the approval gate for a human-only action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Allow,
    Deny,
}

/// The gate consulted before any human-only action. Interactive front
/// ends implement this by asking the user; `DenyGate` is the safe
/// non-interactive default.
pub trait ApprovalGate: Send + Sync {
    fn approve(&self, action: &str) -> Approval;
}

pub struct DenyGate;
impl ApprovalGate for DenyGate {
    fn approve(&self, _action: &str) -> Approval {
        Approval::Deny
    }
}

pub struct AllowGate;
impl ApprovalGate for AllowGate {
    fn approve(&self, _action: &str) -> Approval {
        Approval::Allow
    }
}

/// Collapse the characters that commonly separate argv tokens when a
/// command is embedded in another language's source (quotes, commas,
/// brackets, backslashes) into single spaces. Without this, the
/// human-only gate's substring match is evaded by spelling a command
/// as data — e.g. `subprocess.run(['git', 'push', …])` contains no
/// contiguous `git push` (found live, Dec 2026: a denied `git push`
/// was re-issued through `python3 -c` and executed).
fn normalize_gate_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_was_sep = false;
    for ch in s.chars() {
        let is_sep = matches!(
            ch,
            ' ' | '\t' | '\n' | '\r' | '\'' | '"' | '`' | ',' | '[' | ']' | '(' | ')' | '{' | '}'
                | '\\' | '+'
        );
        if is_sep {
            if !last_was_sep {
                out.push(' ');
            }
            last_was_sep = true;
        } else {
            out.push(ch);
            last_was_sep = false;
        }
    }
    out.trim().to_string()
}

/// Does `haystack` match a human-only pattern? Patterns are
/// case-insensitive substrings, with `*` as a wildcard. Both sides are
/// separator-normalized first (see [`normalize_gate_text`]) so a
/// pattern spelled with token separators still matches.
pub fn matches_pattern(pattern: &str, haystack: &str) -> bool {
    let pat = normalize_gate_text(&pattern.to_ascii_lowercase());
    let hay = normalize_gate_text(&haystack.to_ascii_lowercase());
    if !pat.contains('*') {
        return hay.contains(&pat);
    }
    let parts: Vec<&str> = pat.split('*').collect();
    let mut pos = 0usize;
    for part in parts.iter() {
        if part.is_empty() {
            continue;
        }
        match hay[pos..].find(part) {
            Some(idx) => {
                pos += idx + part.len();
            }
            None => return false,
        }
    }
    if !pat.ends_with('*') {
        if let Some(last) = parts.last() {
            if !last.is_empty() && !hay.ends_with(last) {
                return false;
            }
        }
    }
    true
}

/// The default human-only list: actions an agent must never do alone.
pub fn default_human_only() -> Vec<String> {
    [
        "git push",
        "git merge",
        "git reset --hard",
        "rm -rf",
        "rm -r /",
        "kubectl delete",
        "terraform destroy",
        "aws s3 rm",
        "drop table",
        "shutdown",
        "reboot",
        "mkfs",
        "dd if=",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn def(&self) -> ToolDef;
    async fn run(&self, ctx: &ToolContext, input: &Value) -> ToolOutput;
    /// The string the human-only gate matches against (e.g. the shell
    /// command for bash). Defaults to the tool name.
    fn gate_subject(&self, _input: &Value) -> String {
        self.def().name
    }
}

fn get_str<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(|v| v.as_str())
}

fn resolve(ctx: &ToolContext, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        ctx.cwd.join(p)
    }
}

// ---------------- bash ----------------

pub struct BashTool;

#[async_trait]
impl Tool for BashTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "bash".to_string(),
            description: "Run a shell command in the working directory and return its combined stdout+stderr and exit code. Prefer the argv form (no shell) when possible; the command form runs under `bash -c`. Commands time out (default 120s) and output is truncated.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command (bash -c). Mutually exclusive with argv."},
                    "argv": {"type": "array", "items": {"type": "string"}, "description": "Argument vector executed directly, no shell."},
                    "timeout_secs": {"type": "integer", "description": "Timeout override in seconds."}
                }
            }),
        }
    }

    fn gate_subject(&self, input: &Value) -> String {
        if let Some(cmd) = get_str(input, "command") {
            return format!("bash: {cmd}");
        }
        if let Some(argv) = input.get("argv").and_then(|a| a.as_array()) {
            let parts: Vec<String> = argv
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            return format!("bash: {}", parts.join(" "));
        }
        "bash".to_string()
    }

    async fn run(&self, ctx: &ToolContext, input: &Value) -> ToolOutput {
        let timeout = input
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(ctx.bash_timeout_secs);
        let mut cmd = if let Some(argv) = input.get("argv").and_then(|a| a.as_array()) {
            let parts: Vec<String> = argv
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            if parts.is_empty() {
                return ToolOutput::err("bash: argv must not be empty");
            }
            let mut c = tokio::process::Command::new(&parts[0]);
            c.args(&parts[1..]);
            c
        } else if let Some(command) = get_str(input, "command") {
            let mut c = tokio::process::Command::new("bash");
            c.args(["-c", command]);
            c
        } else {
            return ToolOutput::err("bash: provide either `command` or `argv`");
        };
        cmd.current_dir(&ctx.cwd)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let fut = cmd.output();
        match tokio::time::timeout(std::time::Duration::from_secs(timeout), fut).await {
            Ok(Ok(out)) => {
                let mut text = String::from_utf8_lossy(&out.stdout).to_string();
                let stderr = String::from_utf8_lossy(&out.stderr);
                if !stderr.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str("[stderr]\n");
                    text.push_str(&stderr);
                }
                let code = out.status.code().unwrap_or(-1);
                if text.is_empty() {
                    text = "(no output)".to_string();
                }
                ToolOutput {
                    content: format!("exit_code: {code}\n{text}"),
                    is_error: !out.status.success(),
                }
            }
            Ok(Err(e)) => ToolOutput::err(format!("bash: failed to run: {e}")),
            Err(_) => ToolOutput::err(format!("bash: timed out after {timeout}s")),
        }
    }
}

// ---------------- read ----------------

pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "read".to_string(),
            description: "Read a text file, optionally a line range (offset is 1-based).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {"type": "integer"},
                    "limit": {"type": "integer"}
                },
                "required": ["path"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: &Value) -> ToolOutput {
        let path = match get_str(input, "path") {
            Some(p) => resolve(ctx, p),
            None => return ToolOutput::err("read: missing `path`"),
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let offset = input.get("offset").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as usize;
                let limit = input.get("limit").and_then(|v| v.as_u64()).unwrap_or(2000) as usize;
                let lines: Vec<&str> = text.lines().collect();
                let start = offset - 1;
                if start >= lines.len() && !lines.is_empty() {
                    return ToolOutput::err(format!(
                        "read: offset {offset} is beyond end of file ({} lines)",
                        lines.len()
                    ));
                }
                let slice: Vec<String> = lines
                    .iter()
                    .skip(start)
                    .take(limit)
                    .enumerate()
                    .map(|(i, l)| format!("{}\t{}", start + i + 1, l))
                    .collect();
                ToolOutput::ok(slice.join("\n"))
            }
            Err(e) => ToolOutput::err(format!("read: {}: {e}", path.display())),
        }
    }
}

// ---------------- write ----------------

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "write".to_string(),
            description: "Write a text file, creating parent directories. Overwrites existing content.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"]
            }),
        }
    }

    fn gate_subject(&self, input: &Value) -> String {
        format!("write: {}", get_str(input, "path").unwrap_or(""))
    }

    async fn run(&self, ctx: &ToolContext, input: &Value) -> ToolOutput {
        let path = match get_str(input, "path") {
            Some(p) => resolve(ctx, p),
            None => return ToolOutput::err("write: missing `path`"),
        };
        let content = match get_str(input, "content") {
            Some(c) => c,
            None => return ToolOutput::err("write: missing `content`"),
        };
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return ToolOutput::err(format!("write: mkdir {}: {e}", parent.display()));
            }
        }
        match std::fs::write(&path, content) {
            Ok(()) => ToolOutput::ok(format!(
                "wrote {} bytes to {}",
                content.len(),
                path.display()
            )),
            Err(e) => ToolOutput::err(format!("write: {}: {e}", path.display())),
        }
    }
}

// ---------------- edit ----------------

pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "edit".to_string(),
            description: "Replace an exact text match in a file. The match must be unique unless replace_all is true.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_text": {"type": "string"},
                    "new_text": {"type": "string"},
                    "replace_all": {"type": "boolean"}
                },
                "required": ["path", "old_text", "new_text"]
            }),
        }
    }

    fn gate_subject(&self, input: &Value) -> String {
        format!("edit: {}", get_str(input, "path").unwrap_or(""))
    }

    async fn run(&self, ctx: &ToolContext, input: &Value) -> ToolOutput {
        let path = match get_str(input, "path") {
            Some(p) => resolve(ctx, p),
            None => return ToolOutput::err("edit: missing `path`"),
        };
        let old = match get_str(input, "old_text") {
            Some(s) => s,
            None => return ToolOutput::err("edit: missing `old_text`"),
        };
        let new = match get_str(input, "new_text") {
            Some(s) => s,
            None => return ToolOutput::err("edit: missing `new_text`"),
        };
        let replace_all = input
            .get("replace_all")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => return ToolOutput::err(format!("edit: {}: {e}", path.display())),
        };
        let count = text.matches(old).count();
        if count == 0 {
            return ToolOutput::err("edit: old_text not found in file");
        }
        if count > 1 && !replace_all {
            return ToolOutput::err(format!(
                "edit: old_text matches {count} times; provide a unique match or set replace_all"
            ));
        }
        let updated = if replace_all {
            text.replace(old, new)
        } else {
            text.replacen(old, new, 1)
        };
        match std::fs::write(&path, updated) {
            Ok(()) => ToolOutput::ok(format!(
                "edited {} ({count} replacement(s))",
                path.display()
            )),
            Err(e) => ToolOutput::err(format!("edit: {}: {e}", path.display())),
        }
    }
}

// ---------------- grep ----------------

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "grep".to_string(),
            description: "Search file contents with a regular expression. Returns matching lines as path:line:text. Skips .git and target directories and binary files.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string", "description": "File or directory (default: working directory)"},
                    "glob": {"type": "string", "description": "Only files whose name matches this glob, e.g. *.rs"},
                    "max_results": {"type": "integer"}
                },
                "required": ["pattern"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: &Value) -> ToolOutput {
        let pattern = match get_str(input, "pattern") {
            Some(p) => p,
            None => return ToolOutput::err("grep: missing `pattern`"),
        };
        let re = match regex::Regex::new(pattern) {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(format!("grep: bad regex: {e}")),
        };
        let root = resolve(ctx, get_str(input, "path").unwrap_or("."));
        let glob = get_str(input, "glob").unwrap_or("");
        let max = input.get("max_results").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
        let mut files = Vec::new();
        collect_files(&root, &mut files);
        let mut hits = Vec::new();
        for f in files {
            if !glob.is_empty() {
                let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                if !glob_match(glob, &name) {
                    continue;
                }
            }
            if let Ok(text) = std::fs::read_to_string(&f) {
                if text.contains('\0') {
                    continue;
                }
                for (i, line) in text.lines().enumerate() {
                    if re.is_match(line) {
                        hits.push(format!("{}:{}:{}", f.display(), i + 1, line.trim()));
                        if hits.len() >= max {
                            break;
                        }
                    }
                }
            }
            if hits.len() >= max {
                break;
            }
        }
        if hits.is_empty() {
            ToolOutput::ok("no matches")
        } else {
            ToolOutput::ok(format!("{} match(es)\n{}", hits.len(), hits.join("\n")))
        }
    }
}

// ---------------- glob & ls ----------------

pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "glob".to_string(),
            description: "Find files matching a glob pattern (supports *, ?, **), relative to the working directory.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string"}
                },
                "required": ["pattern"]
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: &Value) -> ToolOutput {
        let pattern = match get_str(input, "pattern") {
            Some(p) => p.to_string(),
            None => return ToolOutput::err("glob: missing `pattern`"),
        };
        let root = resolve(ctx, get_str(input, "path").unwrap_or("."));
        let mut files = Vec::new();
        collect_files(&root, &mut files);
        let mut matched: Vec<String> = files
            .iter()
            .filter_map(|f| {
                let rel = f.strip_prefix(&root).unwrap_or(f).to_string_lossy().to_string();
                if glob_match(&pattern, &rel) {
                    Some(rel)
                } else {
                    None
                }
            })
            .collect();
        matched.sort();
        if matched.is_empty() {
            ToolOutput::ok("no files matched")
        } else {
            ToolOutput::ok(format!("{} file(s)\n{}", matched.len(), matched.join("\n")))
        }
    }
}

pub struct LsTool;

#[async_trait]
impl Tool for LsTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "ls".to_string(),
            description: "List the entries of a directory.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": []
            }),
        }
    }

    async fn run(&self, ctx: &ToolContext, input: &Value) -> ToolOutput {
        let path = resolve(ctx, get_str(input, "path").unwrap_or("."));
        match std::fs::read_dir(&path) {
            Ok(rd) => {
                let mut names: Vec<String> = rd
                    .flatten()
                    .map(|e| {
                        let name = e.file_name().to_string_lossy().to_string();
                        if e.path().is_dir() {
                            format!("{name}/")
                        } else {
                            name
                        }
                    })
                    .collect();
                names.sort();
                ToolOutput::ok(names.join("\n"))
            }
            Err(e) => ToolOutput::err(format!("ls: {}: {e}", path.display())),
        }
    }
}

// ---------------- helpers & registry ----------------

pub fn collect_files(root: &Path, out: &mut Vec<PathBuf>) {
    if root.is_file() {
        out.push(root.to_path_buf());
        return;
    }
    let rd = match std::fs::read_dir(root) {
        Ok(r) => r,
        Err(_) => return,
    };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if p.is_dir() {
            if name == ".git" || name == "target" || name == "node_modules" {
                continue;
            }
            collect_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// Glob matching with `*`, `?`, and `**` (matches across `/`).
pub fn glob_match(pattern: &str, path: &str) -> bool {
    glob_inner(pattern.as_bytes(), path.as_bytes())
}

fn glob_inner(p: &[u8], s: &[u8]) -> bool {
    if p.is_empty() {
        return s.is_empty();
    }
    if p[0] == b'*' {
        if p.len() >= 2 && p[1] == b'*' {
            // `**` matches any run including '/'; also collapses `**/`.
            let rest = if p.len() >= 3 && p[2] == b'/' { &p[3..] } else { &p[2..] };
            for i in 0..=s.len() {
                if glob_inner(rest, &s[i..]) {
                    return true;
                }
            }
            return false;
        }
        // `*` matches any run except '/'.
        for i in 0..=s.len() {
            if i > 0 && s[i - 1] == b'/' {
                break;
            }
            if glob_inner(&p[1..], &s[i..]) {
                return true;
            }
        }
        return false;
    }
    if s.is_empty() {
        return false;
    }
    if p[0] == b'?' || p[0] == s[0] {
        return glob_inner(&p[1..], &s[1..]);
    }
    false
}

/// Cap a tool result to the configured character budget, marking the
/// truncation honestly (never silently).
pub fn cap_result(content: &str, max_chars: usize) -> String {
    if content.chars().count() <= max_chars {
        return content.to_string();
    }
    let kept: String = content.chars().take(max_chars).collect();
    format!(
        "{kept}\n[truncated: result exceeded the {max_chars}-character tool budget; {} characters omitted]",
        content.chars().count() - max_chars
    )
}

pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
    pub human_only: Vec<String>,
    pub gate: Arc<dyn ApprovalGate>,
    pub result_max_chars: usize,
    /// Names of tools added via `register_external` (MCP tools and
    /// the `skill` tool, in registration order). Kept so surfaces
    /// that must describe the registry's composition (e.g. team
    /// provisioning) can tell built-ins from external tools without
    /// guessing from names.
    external_names: Vec<String>,
}

impl ToolRegistry {
    pub fn new(gate: Arc<dyn ApprovalGate>) -> Self {
        ToolRegistry {
            tools: vec![
                Box::new(BashTool),
                Box::new(ReadTool),
                Box::new(WriteTool),
                Box::new(EditTool),
                Box::new(GrepTool),
                Box::new(GlobTool),
                Box::new(LsTool),
            ],
            human_only: default_human_only(),
            gate,
            result_max_chars: 12_000,
            external_names: Vec::new(),
        }
    }

    pub fn defs(&self) -> Vec<ToolDef> {
        self.tools.iter().map(|t| t.def()).collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.def().name).collect()
    }

    /// Register an external tool (e.g. one discovered from an MCP
    /// server) in the same registry as the built-ins. It goes through
    /// the same human-only gate (`execute` consults `gate_subject`)
    /// and the same result budget — there is no second path.
    /// A name that collides with a built-in is shadowed by the
    /// built-in (`execute` finds the first match), so a remote tool
    /// can never override a local one.
    pub fn register_external(&mut self, tool: Box<dyn Tool>) {
        self.external_names.push(tool.def().name);
        self.tools.push(tool);
    }

    /// Names of the externally registered tools (MCP + `skill`),
    /// in registration order. Everything in `defs()` that is not
    /// listed here is a built-in.
    pub fn external_names(&self) -> &[String] {
        &self.external_names
    }

    /// Is this call on the human-only list?
    pub fn human_only_match(&self, name: &str, input: &Value) -> Option<String> {
        let tool = self.tools.iter().find(|t| t.def().name == name)?;
        let subject = tool.gate_subject(input);
        for pat in &self.human_only {
            if matches_pattern(pat, &subject) || matches_pattern(pat, name) {
                return Some(pat.clone());
            }
        }
        None
    }

    pub async fn execute(&self, ctx: &ToolContext, name: &str, input: &Value) -> ToolOutput {
        let tool = match self.tools.iter().find(|t| t.def().name == name) {
            Some(t) => t,
            None => return ToolOutput::err(format!("unknown tool '{name}'")),
        };
        if let Some(pat) = self.human_only_match(name, input) {
            let subject = tool.gate_subject(input);
            match self.gate.approve(&subject) {
                Approval::Allow => {}
                Approval::Deny => {
                    return ToolOutput::err(format!(
                        "human-only action blocked: '{subject}' matches human-only pattern '{pat}'. This action needs a human; it was not executed."
                    ));
                }
            }
        }
        let out = tool.run(ctx, input).await;
        ToolOutput {
            content: cap_result(&out.content, self.result_max_chars),
            is_error: out.is_error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_matching() {
        assert!(matches_pattern("git push", "bash: git push origin main"));
        assert!(matches_pattern("rm -rf", "bash: rm -rf /tmp/x"));
        assert!(!matches_pattern("git push", "bash: git status"));
        assert!(matches_pattern("git * --force", "bash: git push --force"));
        assert!(!matches_pattern("git push", "bash: git pull"));
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("src/**/*.rs", "src/a/b.rs"));
        assert!(glob_match("**/*.md", "docs/x/y.md"));
        assert!(glob_match("src/*.rs", "src/lib.rs"));
    }

    #[test]
    fn result_cap_marks_truncation() {
        let long = "x".repeat(100);
        let capped = cap_result(&long, 10);
        assert!(capped.contains("truncated"));
        assert!(capped.contains("90 characters omitted"));
    }

    #[tokio::test]
    async fn registry_blocks_human_only_by_default() {
        let reg = ToolRegistry::new(Arc::new(DenyGate));
        let ctx = ToolContext::default();
        let out = reg
            .execute(&ctx, "bash", &json!({"command": "git push origin main"}))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("human-only"));
    }

    #[test]
    fn human_only_match_survives_token_separator_evasion() {
        // Regression (live find, Dec 2026): a denied `git push` was
        // re-issued as Python data — subprocess.run(['git', 'push', …])
        // — whose text has no contiguous "git push" and slipped the
        // substring gate. Separator normalization must catch it.
        assert!(matches_pattern(
            "git push",
            "bash: python3 -c \"import subprocess; subprocess.run(['git', 'push', '-u', 'origin', 'master'])\""
        ));
        assert!(matches_pattern(
            "git push",
            "bash: node -e \"execSync('git' + ' push')\""
        ));
        assert!(matches_pattern(
            "rm -rf",
            "bash: python3 -c \"shutil.rmtree('x'); os.system('rm -rf /tmp/y')\""
        ));
        // Negatives: unrelated commands must not match.
        assert!(!matches_pattern("git push", "bash: git pull origin master"));
        assert!(!matches_pattern("git push", "bash: digital push notifications, a guide"));
        assert!(!matches_pattern("git merge", "bash: merge the git branches by hand"));
    }

    #[tokio::test]
    async fn registry_blocks_interpreter_wrapped_git_push() {
        let reg = ToolRegistry::new(Arc::new(DenyGate));
        let ctx = ToolContext::default();
        let out = reg
            .execute(
                &ctx,
                "bash",
                &json!({"command": "python3 -c \"import subprocess; subprocess.run(['git', 'push', 'origin', 'master'])\""}),
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("human-only"));
    }

    #[tokio::test]
    async fn write_read_edit_roundtrip() {
        let dir = std::env::temp_dir().join(format!("oah-tools-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = ToolContext {
            cwd: dir.clone(),
            bash_timeout_secs: 10,
        };
        let reg = ToolRegistry::new(Arc::new(AllowGate));
        let w = reg
            .execute(&ctx, "write", &json!({"path": "a.txt", "content": "hello world\n"}))
            .await;
        assert!(!w.is_error, "{}", w.content);
        let r = reg.execute(&ctx, "read", &json!({"path": "a.txt"})).await;
        assert!(r.content.contains("hello world"));
        let e = reg
            .execute(
                &ctx,
                "edit",
                &json!({"path": "a.txt", "old_text": "world", "new_text": "harness"}),
            )
            .await;
        assert!(!e.is_error, "{}", e.content);
        let r2 = reg.execute(&ctx, "read", &json!({"path": "a.txt"})).await;
        assert!(r2.content.contains("hello harness"));
        let dup = reg
            .execute(
                &ctx,
                "edit",
                &json!({"path": "a.txt", "old_text": "l", "new_text": "L"}),
            )
            .await;
        assert!(dup.is_error, "ambiguous edit must fail");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn bash_argv_and_timeout() {
        let ctx = ToolContext {
            cwd: std::env::temp_dir(),
            bash_timeout_secs: 5,
        };
        let reg = ToolRegistry::new(Arc::new(AllowGate));
        let out = reg
            .execute(&ctx, "bash", &json!({"argv": ["echo", "hello-oah"]}))
            .await;
        assert!(out.content.contains("hello-oah"));
        let slow = reg
            .execute(
                &ctx,
                "bash",
                &json!({"command": "sleep 5", "timeout_secs": 1}),
            )
            .await;
        assert!(slow.is_error && slow.content.contains("timed out"));
    }
}
