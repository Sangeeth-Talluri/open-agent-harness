//! The built-in tool set: bash, read, write, edit, grep, glob, ls.
//!
//! File intake is bounded before it is anything else: `read` and
//! `grep` scan a file linearly in fixed chunks under a byte
//! budget, keep only a capped prefix of each line, and mark every
//! truncation or budget stop in the result — a hostile file (one
//! huge line with no newline, an endless stream) cannot make the
//! harness allocate or scan without limit, and an incomplete scan
//! never reads as a complete one. Every tool result is also
//! budget-capped before it goes back to the model — over-budget
//! output is truncated from the middle, head and tail kept, the
//! omission marked. Shell commands run
//! non-interactively (stdin closed, pipe-truthful environment
//! defaults). Every call passes the human-only gate first: actions on the
//! configured human-only list (e.g. `git push`, `git merge`, `rm -rf`)
//! are never executed autonomously — they need an approval decision,
//! and in non-interactive mode the default decision is *deny*.
//! Reads are a boundary too: a `read`/`grep` target outside the
//! working directory needs a fresh one-attempt approval, and the
//! standing `--approve-all` opt-in does not cover it. Deletions
//! are a boundary of the same kind: a shell deletion whose target
//! is not literally visible in the command (a glob, a variable or
//! command substitution, targets selected by a search or supplied
//! on stdin, a relative target after a directory change) needs a
//! fresh approval even under `--approve-all`, and is denied when
//! nobody can be asked. A deletion naming its exact literal
//! target keeps the existing behaviour. Agent instruction files
//! (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, `.cursorrules`, at any
//! depth) are a boundary of the same kind: writing or editing
//! one changes the rules future agents in that tree work under,
//! so it needs a fresh one-attempt approval and standing
//! approval never covers it — including shell commands that
//! clearly write to one (output redirection, `tee`, `sed -i`,
//! a `cp`/`mv` destination). Reading one is unchanged. Pattern
//! matching is
//! boundary code too: glob patterns (model-supplied, via `glob`
//! and `grep`'s file filter) are length-bounded and matched in
//! time proportional to pattern × path, so a crafted pattern
//! cannot make the harness spin or recurse without limit, and
//! an over-limit pattern is refused by name instead of silently
//! matching nothing.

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
    /// File checkpoints (see `checkpoints.rs`): when set, the
    /// registry snapshots a file's pre-edit bytes into the open
    /// checkpoint before a `write`/`edit` runs, so the run's file
    /// changes can be rewound. `None` = checkpoints off.
    pub checkpoints: Option<Arc<std::sync::Mutex<crate::checkpoints::CheckpointStore>>>,
    /// OS sandbox policy for the `bash` tool (see `sandbox.rs`).
    /// Default: off — commands run with the user's permissions.
    pub sandbox: crate::sandbox::SandboxPolicy,
}

impl Default for ToolContext {
    fn default() -> Self {
        ToolContext {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            bash_timeout_secs: 120,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        }
    }
}

/// Why an approval was denied. A denial is never just "no":
/// a human declining at the prompt, the approval input closing
/// or erroring before any decision, and there being no approval
/// channel at all are different facts, and the recorded denial
/// names which one happened — an audit that cannot tell "the
/// human said no" from "nobody was ever asked" cannot be
/// trusted. Every variant denies; there is no path where a
/// broken or absent approval channel becomes an approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialReason {
    /// A human was asked and did not approve (any answer other
    /// than an explicit yes, including a bare Enter).
    Declined,
    /// The approval input closed (EOF) before a decision was
    /// given — the channel went away, so the answer is no.
    InputClosed,
    /// Reading the approval input failed before a decision was
    /// given — a broken channel denies, never approves.
    InputError,
    /// No approval channel exists for this run (the
    /// non-interactive default): nobody could be asked.
    NoApprovalChannel,
    /// Standing approval (`--approve-all`) was the only channel
    /// and it does not cover this request.
    StandingApprovalNotCovered,
}

impl DenialReason {
    /// The recorded wording for this reason, used verbatim in
    /// every denial result so the trace and the model see the
    /// same fact.
    pub fn describe(&self) -> &'static str {
        match self {
            DenialReason::Declined => "declined at the approval prompt",
            DenialReason::InputClosed => {
                "approval input closed (EOF) before a decision was given"
            }
            DenialReason::InputError => {
                "approval input errored before a decision was given"
            }
            DenialReason::NoApprovalChannel => {
                "no approval channel is available in this run (non-interactive)"
            }
            DenialReason::StandingApprovalNotCovered => {
                "standing approval (--approve-all) does not cover this request"
            }
        }
    }
}

/// Decision from the approval gate for a human-only action.
/// A denial always carries its [`DenialReason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Allow,
    Deny(DenialReason),
}

/// The declared write scope as an approval request can honestly
/// state it. `Undeclared` (no scope was declared for this
/// registry) and `Unknown` (this call site cannot establish the
/// scope) are different facts and are never conflated: an
/// undeclared scope is a known absence of a bound, an unknown
/// one is a gap in what the human is being shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalWriteScope {
    /// File ownership patterns enforced on `write`/`edit`.
    Declared(Vec<String>),
    /// No write scope declared: `write`/`edit` are bounded only
    /// by the gate (and checkpoints), not by ownership.
    Undeclared,
    /// The call site does not know the write scope that will
    /// govern this action, and says so instead of inventing one.
    Unknown,
}

impl ApprovalWriteScope {
    fn describe(&self) -> String {
        match self {
            ApprovalWriteScope::Declared(patterns) if patterns.is_empty() => {
                "declared, empty — every write/edit target is out of scope".to_string()
            }
            ApprovalWriteScope::Declared(patterns) => {
                format!(
                    "declared [{}] (enforced on write/edit)",
                    patterns.join(", ")
                )
            }
            ApprovalWriteScope::Undeclared => {
                "none declared — write/edit bounded only by this gate".to_string()
            }
            ApprovalWriteScope::Unknown => {
                "unknown — not established at this call site".to_string()
            }
        }
    }
}

/// One gated action, with the exact scope an approval would
/// cover. Approval is one attempt: the gate is consulted fresh
/// for every gated call, nothing is cached, and approving
/// this request approves nothing else — a retry, even of the
/// identical call, asks again. The only standing approval is
/// the explicit `--approve-all` opt-in ([`AllowGate`]), and it
/// covers only requests that allow it: a request with
/// `standing_approval_allowed: false` (a read outside the
/// workspace, a deletion whose target is not literally
/// visible, a write to an agent instruction file) always
/// needs a fresh decision for that attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    /// The tool making the call (e.g. `bash`, `write`, `team`).
    pub tool: String,
    /// The gate subject: what exactly would run (e.g. the shell
    /// command, the write path, the remote tool and its args).
    pub subject: String,
    /// The human-only pattern that matched.
    pub pattern: String,
    /// Working directory the action runs in, when the call site
    /// knows it. `None` is rendered as unknown, never guessed.
    pub cwd: Option<PathBuf>,
    /// Sandbox description for this action (mode, network,
    /// credential visibility, writable roots — or why the
    /// sandbox does not apply to this tool). `None` is rendered
    /// as unknown, never guessed.
    pub sandbox: Option<String>,
    /// Declared write scope, as far as the call site knows it.
    pub write_scope: ApprovalWriteScope,
    /// Whether the standing `--approve-all` opt-in may cover
    /// this request without asking. `true` for ordinary
    /// human-only actions. `false` marks a boundary the user
    /// never pre-approved in bulk — a `read`/`grep` target
    /// outside the working directory, a shell deletion whose
    /// target is not literally visible, or a write to an agent
    /// instruction file — so [`AllowGate`]
    /// denies it and [`StandingGate`] delegates it to a fresh
    /// per-attempt decision instead of allowing it silently.
    pub standing_approval_allowed: bool,
}

impl ApprovalRequest {
    /// Why this request's scope cannot be established, if it
    /// cannot: an empty tool, subject, or pattern means the
    /// human would be approving something unidentifiable, so
    /// call sites deny without consulting the gate — standing
    /// approval (`--approve-all`) does not cover an action
    /// whose scope cannot be stated.
    pub fn unestablished_reason(&self) -> Option<&'static str> {
        if self.tool.trim().is_empty() {
            Some("empty tool name")
        } else if self.subject.trim().is_empty() {
            Some("empty subject")
        } else if self.pattern.trim().is_empty() {
            Some("empty human-only pattern")
        } else {
            None
        }
    }

    /// The scope lines shown to the human being asked. Unknowns
    /// are named as unknown; the one-attempt limit is stated,
    /// not implied.
    pub fn describe_scope(&self) -> String {
        let cwd = match &self.cwd {
            Some(cwd) if !cwd.as_os_str().is_empty() => cwd.display().to_string(),
            _ => "unknown — not established at this call site".to_string(),
        };
        let sandbox = self
            .sandbox
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("unknown — not established at this call site");
        let standing = if self.standing_approval_allowed {
            ""
        } else {
            "\n  standing approval (--approve-all) does not cover this — it needs a fresh approval for this attempt"
        };
        format!(
            "  tool: {}\n  action: {}\n  matched human-only pattern: {}\n  working directory: {cwd}\n  sandbox: {sandbox}\n  write scope: {}\n  approval covers this one attempt only — a retry asks again{standing}",
            self.tool,
            self.subject,
            self.pattern,
            self.write_scope.describe(),
        )
    }
}

/// The gate consulted before any human-only action, once per
/// attempt. Interactive front ends implement this by asking the
/// user, showing the request's exact scope; `DenyGate` is the
/// safe non-interactive default, and `AllowGate` is the
/// standing-approval opt-in behind `--approve-all`.
pub trait ApprovalGate: Send + Sync {
    fn approve(&self, request: &ApprovalRequest) -> Approval;
}

pub struct DenyGate;
impl ApprovalGate for DenyGate {
    fn approve(&self, _request: &ApprovalRequest) -> Approval {
        Approval::Deny(DenialReason::NoApprovalChannel)
    }
}

/// Standing approval: every human-only action is allowed
/// without asking. Only constructed for the explicit
/// `--approve-all` opt-in; the default paths ask per attempt
/// or deny. A request that forbids standing approval (a read
/// outside the workspace, a deletion whose target is not
/// literally visible, a write to an agent instruction file)
/// is denied here, never silently covered: `--approve-all`
/// was given for the human-only list, not as a blanket
/// licence to read anywhere on disk, to delete whatever a
/// glob, variable, or search happens to select, or to change
/// the rules future agents work under.
pub struct AllowGate;
impl ApprovalGate for AllowGate {
    fn approve(&self, request: &ApprovalRequest) -> Approval {
        if request.standing_approval_allowed {
            Approval::Allow
        } else {
            Approval::Deny(DenialReason::StandingApprovalNotCovered)
        }
    }
}

/// Standing approval with a fresh-decision fallback: requests
/// standing approval may cover are allowed without asking;
/// requests it may not cover are delegated to the wrapped
/// gate for a one-attempt decision. This is `--approve-all`
/// in an interactive front end — the human-only list runs
/// unasked, but an outside-workspace read, a deletion with a
/// non-literal target, and an instruction-file write still
/// prompt.
/// Without a human to delegate to, the front end uses plain
/// [`AllowGate`] and such reads are denied.
pub struct StandingGate {
    fresh: Arc<dyn ApprovalGate>,
}

impl StandingGate {
    pub fn new(fresh: Arc<dyn ApprovalGate>) -> Self {
        StandingGate { fresh }
    }
}

impl ApprovalGate for StandingGate {
    fn approve(&self, request: &ApprovalRequest) -> Approval {
        if request.standing_approval_allowed {
            Approval::Allow
        } else {
            self.fresh.approve(request)
        }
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

/// `abs` relative to `base`, both lexically normalized first (so
/// `src/../secret` cannot pose as in-scope), as a forward-slash
/// string. `None` when `abs` is not under `base`.
fn relative_to(base: &Path, abs: &Path) -> Option<String> {
    let base_abs = if base.is_absolute() {
        base.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(base)
    };
    let abs_abs = if abs.is_absolute() {
        abs.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(abs)
    };
    let base_n = crate::checkpoints::normalize_lexical(&base_abs);
    let abs_n = crate::checkpoints::normalize_lexical(&abs_abs);
    let rel = abs_n.strip_prefix(&base_n).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

/// Is `abs` outside the workspace rooted at `base`? Lexical
/// containment first (normalized, so `src/../../etc` cannot
/// pose as inside), then — when both paths exist — canonical
/// containment, so a symlink inside the workspace pointing
/// out of it counts as outside: the read would follow it
/// there. A target that does not exist keeps its lexical
/// verdict; the tool itself reports the missing file. The
/// check fails closed: a path spelled through a different
/// alias of the workspace (another symlink to the same tree)
/// is lexically outside and asks, even though it lands inside.
fn path_is_outside_workspace(base: &Path, abs: &Path) -> bool {
    if relative_to(base, abs).is_none() {
        return true;
    }
    if let (Ok(base_c), Ok(abs_c)) = (
        std::fs::canonicalize(base),
        std::fs::canonicalize(abs),
    ) {
        return abs_c.strip_prefix(&base_c).is_err();
    }
    false
}

/// The resolved target when a `read`/`grep` call aims outside
/// the working directory, `None` otherwise (inside target, a
/// different tool, or no path to judge — the tool reports its
/// own missing-path error). `grep` without a path searches
/// the working directory itself, which is inside by
/// definition. Only the named target is judged: symlinks
/// nested inside an in-workspace `grep` tree, and the other
/// tools (`bash`, `glob`, `ls`, `write`, `edit`), keep their
/// existing bounds — this slice gates the direct read target.
fn outside_workspace_read_target(
    ctx: &ToolContext,
    name: &str,
    input: &Value,
) -> Option<PathBuf> {
    let path_str = match name {
        "read" => get_str(input, "path")?,
        "grep" => get_str(input, "path").unwrap_or("."),
        _ => return None,
    };
    if path_str.trim().is_empty() {
        return None;
    }
    let abs = resolve(ctx, path_str);
    if path_is_outside_workspace(&ctx.cwd, &abs) {
        Some(abs)
    } else {
        None
    }
}

// ---------------- non-literal deletion boundary ----------------
//
// A deletion is only as reviewable as its target. `rm -rf build`
// names exactly what goes; `rm -rf *`, `rm -rf "$DIR"`,
// `rm -rf $(cat list)`, `find . -name '*.tmp' -delete`, and
// `ls | xargs rm` do not — what actually gets deleted is decided
// by the filesystem, the environment, or another command's
// output at run time, none of which the human approving (or the
// standing `--approve-all` opt-in given earlier) can see. So a
// shell deletion whose target is not literally visible in the
// command needs a fresh one-attempt approval, exactly like an
// outside-workspace read: asked interactively, denied when
// nobody can be asked, never covered by standing approval.
// Literal-target deletions keep their existing behaviour (the
// human-only list still governs `rm -rf <literal>`).
//
// This is a text analysis of the command, not a shell: it
// tokenizes respecting quotes and escapes (so `rm -rf '*'` and
// `echo rm -rf *` are not flagged), recurses into command and
// process substitutions and nested `sh -c`/`eval`, and fails
// safe — an unrecognized shape that still names a deletion
// command with an expansion in it asks, rather than running.
// Deletion hidden inside another language's code, an alias, or
// a script file is not seen here; the human-only list remains
// the bound for those.

const DELETE_GLOB: &str = "glob pattern in the deletion target";
const DELETE_EXPANSION: &str = "variable or command substitution in the deletion target";
const DELETE_HOME: &str = "the home directory itself as the deletion target";
const DELETE_AFTER_CD: &str = "relative deletion target after a directory change";
const DELETE_STDIN: &str = "deletion targets supplied on standard input, not named";
const DELETE_SEARCH: &str = "deletion targets selected by a search, not named";
const DELETE_WHOLE_TREE: &str = "deletion target not named — the whole tree is in scope";
const DELETE_NESTED: &str = "nested shell command too deep to inspect";

#[derive(Debug, Clone, PartialEq, Eq)]
enum ShellTokKind {
    Word,
    Sep,
    Redirect,
}

/// One shell token as the boundary analysis sees it: the word
/// text with quotes removed, plus the ways its run-time value
/// can differ from that text. `inner` holds command/process
/// substitution bodies, which execute and are analyzed too.
#[derive(Debug, Clone)]
struct ShellTok {
    text: String,
    kind: ShellTokKind,
    expansion: bool,
    glob: bool,
    tilde_home: bool,
    inner: Vec<String>,
    /// Redirect only: the following word is the redirect's
    /// target, not an argument of the command.
    consumes_next: bool,
}

impl ShellTok {
    fn word() -> Self {
        ShellTok {
            text: String::new(),
            kind: ShellTokKind::Word,
            expansion: false,
            glob: false,
            tilde_home: false,
            inner: Vec::new(),
            consumes_next: false,
        }
    }

    fn literal(text: &str) -> Self {
        ShellTok {
            text: text.to_string(),
            ..ShellTok::word()
        }
    }

    /// Why this word's run-time value is not literally visible,
    /// if it is not.
    fn nonliteral_reason(&self) -> Option<&'static str> {
        if self.expansion {
            Some(DELETE_EXPANSION)
        } else if self.glob {
            Some(DELETE_GLOB)
        } else if self.tilde_home {
            Some(DELETE_HOME)
        } else {
            None
        }
    }
}

/// Consume a balanced `(...)` starting at `chars[*i] == '('`,
/// returning the inner text. Quotes and escapes inside are
/// honoured so a paren in a quoted string does not close it.
fn consume_balanced(chars: &[char], i: &mut usize) -> String {
    let mut inner = String::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    while *i < chars.len() {
        let c = chars[*i];
        *i += 1;
        match quote {
            Some(q) => {
                if c == '\\' && q == '"' && *i < chars.len() {
                    inner.push(c);
                    inner.push(chars[*i]);
                    *i += 1;
                } else {
                    if c == q {
                        quote = None;
                    }
                    inner.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    inner.push(c);
                }
                '\\' if *i < chars.len() => {
                    inner.push(c);
                    inner.push(chars[*i]);
                    *i += 1;
                }
                '(' => {
                    depth += 1;
                    if depth > 1 {
                        inner.push(c);
                    }
                }
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return inner;
                    }
                    inner.push(c);
                }
                _ => inner.push(c),
            },
        }
    }
    inner
}

/// Consume a `${...}` starting at `chars[*i] == '{'`, returning
/// the inner text.
fn consume_braced(chars: &[char], i: &mut usize) -> String {
    let mut inner = String::new();
    let mut depth = 0usize;
    while *i < chars.len() {
        let c = chars[*i];
        *i += 1;
        match c {
            '{' => {
                depth += 1;
                if depth > 1 {
                    inner.push(c);
                }
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return inner;
                }
                inner.push(c);
            }
            '\\' if *i < chars.len() => {
                inner.push(c);
                inner.push(chars[*i]);
                *i += 1;
            }
            _ => inner.push(c),
        }
    }
    inner
}

/// Consume a `$...` expansion starting at `chars[*i] == '$'`
/// into `tok`, marking it expanded and keeping any substitution
/// body for recursive analysis. A lone `$` is literal.
fn consume_dollar(chars: &[char], i: &mut usize, tok: &mut ShellTok) {
    let next = chars.get(*i + 1).copied();
    match next {
        Some('(') => {
            *i += 1; // at '('
            let inner = consume_balanced(chars, i);
            tok.expansion = true;
            tok.text.push_str("$(...)");
            tok.inner.push(inner);
        }
        Some('{') => {
            *i += 1; // at '{'
            let inner = consume_braced(chars, i);
            tok.expansion = true;
            tok.text.push_str("${...}");
            // `${x:-$(...)}` runs the substitution; keep the
            // body so the recursion sees it.
            if inner.contains("$(") || inner.contains('`') {
                tok.inner.push(inner);
            }
        }
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => {
            tok.expansion = true;
            tok.text.push('$');
            *i += 1;
            while *i < chars.len()
                && (chars[*i].is_ascii_alphanumeric() || chars[*i] == '_')
            {
                tok.text.push(chars[*i]);
                *i += 1;
            }
        }
        Some(c) if "@*#?$!-_".contains(c) => {
            tok.expansion = true;
            tok.text.push('$');
            tok.text.push(c);
            *i += 2;
        }
        _ => {
            tok.text.push('$');
            *i += 1;
        }
    }
}

/// Consume a backtick substitution starting at
/// `chars[*i] == '`'` into `tok`.
fn consume_backtick(chars: &[char], i: &mut usize, tok: &mut ShellTok) {
    *i += 1;
    let mut inner = String::new();
    while *i < chars.len() && chars[*i] != '`' {
        if chars[*i] == '\\' && *i + 1 < chars.len() {
            inner.push(chars[*i + 1]);
            *i += 2;
        } else {
            inner.push(chars[*i]);
            *i += 1;
        }
    }
    *i = (*i + 1).min(chars.len()); // closing backtick, if any
    tok.expansion = true;
    tok.text.push_str("`...`");
    tok.inner.push(inner);
}

/// Is the `~` at `chars[i]` the home directory itself (`~`,
/// `~/`, `~user`, `~+`, `~-`) rather than a literal path under
/// it (`~/cache/build` names its target well enough)?
fn tilde_is_home_itself(chars: &[char], i: usize) -> bool {
    match chars.get(i + 1).copied() {
        Some('+') | Some('-') => true,
        _ => {
            let mut j = i + 1;
            while j < chars.len()
                && (chars[j].is_ascii_alphanumeric() || chars[j] == '_' || chars[j] == '-')
            {
                j += 1;
            }
            match chars.get(j).copied() {
                None => true,
                Some('/') => match chars.get(j + 1).copied() {
                    None => true,
                    Some(c) => c.is_whitespace() || ";|&()<>".contains(c),
                },
                Some(c) => c.is_whitespace() || ";|&()<>".contains(c),
            }
        }
    }
}

/// Does the `[` at `chars[i]` open a bracket glob (`[ab]`,
/// `[!a-z]`) rather than being a literal bracket?
fn bracket_is_glob(chars: &[char], i: usize) -> bool {
    let mut j = i + 1;
    if matches!(chars.get(j), Some('!') | Some('^')) {
        j += 1;
    }
    if chars.get(j) == Some(&']') {
        j += 1;
    }
    let start = j;
    while j < chars.len() && chars[j] != ']' {
        if chars[j].is_whitespace() || ";|&()<>".contains(chars[j]) {
            return false;
        }
        j += 1;
    }
    j < chars.len() && j > start
}

/// Tokenize a shell command for the deletion analysis: words
/// (quotes removed, expansion/glob/home flags set), separators
/// (`;`, `&`, `|`, newline, parens, standalone braces), and
/// redirections. Comments and heredoc bodies are data, not
/// commands, and are skipped.
fn tokenize_shell(command: &str) -> Vec<ShellTok> {
    let chars: Vec<char> = command.chars().collect();
    let mut toks: Vec<ShellTok> = Vec::new();
    let mut cur: Option<ShellTok> = None;
    // Heredocs whose bodies start after the next newline:
    // (delimiter, strip leading tabs).
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let mut expecting_heredoc: Option<bool> = None;
    let mut i = 0usize;

    macro_rules! flush {
        () => {
            if let Some(tok) = cur.take() {
                if let Some(strip) = expecting_heredoc.take() {
                    heredocs.push((tok.text.clone(), strip));
                }
                toks.push(tok);
            }
        };
    }
    macro_rules! ensure {
        () => {
            if cur.is_none() {
                cur = Some(ShellTok::word());
            }
        };
    }

    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' | '\t' | '\r' => {
                flush!();
                i += 1;
            }
            '\n' => {
                flush!();
                toks.push(ShellTok {
                    text: "\n".to_string(),
                    kind: ShellTokKind::Sep,
                    ..ShellTok::word()
                });
                i += 1;
                // Heredoc bodies are data until their delimiter
                // line; a deletion spelled inside one is text
                // being written, not a command being run.
                for (delim, strip) in std::mem::take(&mut heredocs) {
                    loop {
                        if i >= chars.len() {
                            break;
                        }
                        let start = i;
                        while i < chars.len() && chars[i] != '\n' {
                            i += 1;
                        }
                        let line: String = chars[start..i].iter().collect();
                        if i < chars.len() {
                            i += 1; // the newline
                        }
                        let line = line.trim_end_matches('\r');
                        let line = if strip {
                            line.trim_start_matches('\t')
                        } else {
                            line
                        };
                        if line == delim {
                            break;
                        }
                    }
                }
            }
            '#' if cur.is_none() => {
                // Comment: skip to the newline (which still
                // separates commands).
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            ';' | '|' | '(' | ')' => {
                flush!();
                toks.push(ShellTok {
                    text: c.to_string(),
                    kind: ShellTokKind::Sep,
                    ..ShellTok::word()
                });
                i += 1;
                // `||`, `|&`, `;;` are one separator.
                if (c == '|' || c == ';')
                    && matches!(chars.get(i), Some('&') | Some('|') | Some(';'))
                {
                    i += 1;
                }
            }
            '&' if chars.get(i + 1) != Some(&'>') => {
                flush!();
                toks.push(ShellTok {
                    text: "&".to_string(),
                    kind: ShellTokKind::Sep,
                    ..ShellTok::word()
                });
                i += 1;
                if chars.get(i) == Some(&'&') {
                    i += 1;
                }
            }
            '<' | '>' | '&' => {
                // Process substitution `<(...)` / `>(...)`: a
                // word whose body executes.
                if (c == '<' || c == '>') && chars.get(i + 1) == Some(&'(') {
                    ensure!();
                    i += 1; // at '('
                    let inner = consume_balanced(&chars, &mut i);
                    let tok = cur.as_mut().unwrap();
                    tok.expansion = true;
                    tok.text.push_str("<(...)");
                    tok.inner.push(inner);
                    continue;
                }
                flush!();
                let mut op = String::new();
                let mut consumes_next = true;
                if c == '&' {
                    // `&>file` / `&>>file`
                    op.push('&');
                    i += 1;
                    while chars.get(i) == Some(&'>') {
                        op.push('>');
                        i += 1;
                    }
                } else {
                    op.push(c);
                    i += 1;
                    if chars.get(i) == Some(&c) {
                        op.push(c);
                        i += 1;
                        if c == '<' && chars.get(i) == Some(&'<') {
                            op.push('<'); // herestring `<<<`
                            i += 1;
                        } else if c == '<' {
                            // Heredoc `<<[-]DELIM`
                            let strip = chars.get(i) == Some(&'-');
                            if strip {
                                op.push('-');
                                i += 1;
                            }
                            expecting_heredoc = Some(strip);
                        }
                    } else if c == '>' && chars.get(i) == Some(&'|') {
                        op.push('|'); // `>|` clobber
                        i += 1;
                    }
                    if chars.get(i) == Some(&'&') {
                        // `>&1`, `<&-` name a descriptor, not a
                        // following word; `>&file` redirects
                        // both streams to the following word.
                        let after = chars.get(i + 1).copied();
                        if matches!(after, Some(d) if d.is_ascii_digit() || d == '-') {
                            op.push('&');
                            i += 1;
                            while matches!(chars.get(i), Some(d) if d.is_ascii_digit() || *d == '-')
                            {
                                op.push(chars[i]);
                                i += 1;
                            }
                            consumes_next = false;
                        } else {
                            op.push('&');
                            i += 1;
                        }
                    }
                }
                toks.push(ShellTok {
                    text: op,
                    kind: ShellTokKind::Redirect,
                    consumes_next,
                    ..ShellTok::word()
                });
            }
            '\'' => {
                ensure!();
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    cur.as_mut().unwrap().text.push(chars[i]);
                    i += 1;
                }
                i = (i + 1).min(chars.len());
            }
            '"' => {
                ensure!();
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    match chars[i] {
                        '\\'
                            if matches!(
                                chars.get(i + 1),
                                Some('$') | Some('`') | Some('"') | Some('\\')
                            ) =>
                        {
                            cur.as_mut().unwrap().text.push(chars[i + 1]);
                            i += 2;
                        }
                        '$' => {
                            let mut tok = cur.take().unwrap();
                            consume_dollar(&chars, &mut i, &mut tok);
                            cur = Some(tok);
                        }
                        '`' => {
                            let mut tok = cur.take().unwrap();
                            consume_backtick(&chars, &mut i, &mut tok);
                            cur = Some(tok);
                        }
                        ch => {
                            cur.as_mut().unwrap().text.push(ch);
                            i += 1;
                        }
                    }
                }
                i = (i + 1).min(chars.len());
            }
            '\\' => {
                if chars.get(i + 1) == Some(&'\n') {
                    i += 2; // line continuation
                } else if i + 1 < chars.len() {
                    ensure!();
                    cur.as_mut().unwrap().text.push(chars[i + 1]);
                    i += 2;
                } else {
                    ensure!();
                    cur.as_mut().unwrap().text.push('\\');
                    i += 1;
                }
            }
            '$' => {
                ensure!();
                let mut tok = cur.take().unwrap();
                consume_dollar(&chars, &mut i, &mut tok);
                cur = Some(tok);
            }
            '`' => {
                ensure!();
                let mut tok = cur.take().unwrap();
                consume_backtick(&chars, &mut i, &mut tok);
                cur = Some(tok);
            }
            '*' | '?' => {
                ensure!();
                let tok = cur.as_mut().unwrap();
                tok.glob = true;
                tok.text.push(c);
                i += 1;
            }
            '[' => {
                ensure!();
                let tok = cur.as_mut().unwrap();
                if bracket_is_glob(&chars, i) {
                    tok.glob = true;
                }
                tok.text.push(c);
                i += 1;
            }
            '~' => {
                ensure!();
                let tok = cur.as_mut().unwrap();
                if tok.text.is_empty() && tilde_is_home_itself(&chars, i) {
                    tok.tilde_home = true;
                }
                tok.text.push(c);
                i += 1;
            }
            '{' | '}'
                if cur.is_none()
                    && matches!(
                        chars.get(i + 1),
                        None | Some(' ')
                            | Some('\t')
                            | Some('\n')
                            | Some(';')
                            | Some('&')
                            | Some('|')
                    ) =>
            {
                toks.push(ShellTok {
                    text: c.to_string(),
                    kind: ShellTokKind::Sep,
                    ..ShellTok::word()
                });
                i += 1;
            }
            _ => {
                ensure!();
                cur.as_mut().unwrap().text.push(c);
                i += 1;
            }
        }
    }
    flush!();
    toks
}

fn shell_basename(text: &str) -> &str {
    text.rsplit('/').next().unwrap_or(text)
}

fn is_env_assignment(text: &str) -> bool {
    match text.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

/// Skip flag words starting at `*idx`; a flag listed in
/// `arg_flags` also skips the word after it. `--` ends flags.
fn skip_shell_flags(words: &[&ShellTok], idx: &mut usize, arg_flags: &[&str]) {
    while *idx < words.len() {
        let text = words[*idx].text.as_str();
        if text == "--" {
            *idx += 1;
            return;
        }
        if !text.starts_with('-') || text == "-" {
            return;
        }
        *idx += if arg_flags.contains(&text) { 2 } else { 1 };
    }
}

/// The script of a `sh -c '...'`-shaped word list (command word
/// first), if it has one.
fn shell_c_script<'a>(words: &[&'a ShellTok]) -> Option<&'a str> {
    let mut idx = 1;
    while idx < words.len() {
        let text = words[idx].text.as_str();
        if text == "-c"
            || (text.starts_with('-')
                && !text.starts_with("--")
                && text.len() > 1
                && text[1..].contains('c'))
        {
            return words.get(idx + 1).map(|w| w.text.as_str());
        }
        if !text.starts_with('-') || text == "--" {
            return None;
        }
        idx += 1;
    }
    None
}

const DELETION_COMMANDS: &[&str] = &["rm", "rmdir", "unlink", "shred"];
const SHELL_COMMANDS: &[&str] = &["bash", "sh", "zsh", "dash", "ksh", "ash"];

/// Judge the operands of a deletion command (`rm`, `git rm`,
/// ...): flags are skipped (an expansion among them can smuggle
/// `-rf` in, so it counts), every operand must be literal, and
/// a relative operand after a directory change no longer names
/// where it lands. `arg_flags` take a separate value word that
/// is not an operand.
fn deletion_operands_reason(
    rest: &[&ShellTok],
    cd_seen: bool,
    arg_flags: &[&str],
) -> Option<&'static str> {
    let mut seen_dashdash = false;
    let mut idx = 0;
    while idx < rest.len() {
        let word = rest[idx];
        idx += 1;
        if !seen_dashdash && word.text == "--" {
            seen_dashdash = true;
            continue;
        }
        if !seen_dashdash && word.text.starts_with('-') && word.text.len() > 1 {
            if let Some(reason) = word.nonliteral_reason() {
                return Some(reason);
            }
            if arg_flags.contains(&word.text.as_str()) {
                idx += 1; // its value is not an operand
            }
            continue;
        }
        if let Some(reason) = word.nonliteral_reason() {
            return Some(reason);
        }
        if cd_seen && !word.text.starts_with('/') {
            return Some(DELETE_AFTER_CD);
        }
    }
    None
}

/// Analyze one simple command (words between separators).
/// Returns the boundary reason, if any, and whether the command
/// changes the working directory for what follows.
fn analyze_simple_command(
    words_in: &[ShellTok],
    cd_seen: bool,
    depth: usize,
) -> (Option<&'static str>, bool) {
    // Redirections and their targets are not arguments.
    let mut words: Vec<&ShellTok> = Vec::new();
    let mut skip_next = false;
    for tok in words_in {
        if skip_next {
            skip_next = false;
            continue;
        }
        if tok.kind == ShellTokKind::Redirect {
            skip_next = tok.consumes_next;
            continue;
        }
        words.push(tok);
    }

    // Strip leading keywords, assignments, and wrappers until
    // the command word itself stands first.
    let mut idx = 0usize;
    loop {
        if idx >= words.len() {
            return (None, false);
        }
        let word = words[idx];
        let base = shell_basename(&word.text);
        if matches!(
            base,
            "if" | "then" | "else" | "elif" | "while" | "until" | "do" | "!" | "time"
        ) {
            idx += 1;
            continue;
        }
        if matches!(base, "for" | "case" | "select") {
            // Loop/case header: the body is a later simple
            // command and is judged there.
            return (None, false);
        }
        if is_env_assignment(&word.text) {
            idx += 1;
            continue;
        }
        match base {
            "sudo" => {
                idx += 1;
                skip_shell_flags(
                    &words,
                    &mut idx,
                    &["-u", "-g", "-h", "-p", "-C", "-T", "-t", "--user", "--group"],
                );
            }
            "env" => {
                idx += 1;
                loop {
                    if idx >= words.len() {
                        return (None, false);
                    }
                    let text = words[idx].text.as_str();
                    if text == "-S" || text == "--split-string" {
                        // The next word is split and run as a
                        // command line of its own.
                        return match words.get(idx + 1) {
                            Some(script) => {
                                (analyze_shell(&script.text, cd_seen, depth + 1), false)
                            }
                            None => (None, false),
                        };
                    }
                    if let Some(script) = text.strip_prefix("--split-string=") {
                        return (analyze_shell(script, cd_seen, depth + 1), false);
                    }
                    if is_env_assignment(text) {
                        idx += 1;
                    } else if text == "-u" || text == "--unset" {
                        idx += 2;
                    } else if text.starts_with('-') && text.len() > 1 {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "command" | "builtin" => {
                // `command -v rm` prints a path; it runs
                // nothing.
                let mut j = idx + 1;
                while j < words.len() && words[j].text.starts_with('-') {
                    if words[j].text.contains('v') || words[j].text.contains('V') {
                        return (None, false);
                    }
                    j += 1;
                }
                idx += 1;
                skip_shell_flags(&words, &mut idx, &[]);
            }
            "exec" => {
                idx += 1;
                skip_shell_flags(&words, &mut idx, &["-a"]);
            }
            "nohup" | "setsid" | "busybox" => {
                idx += 1;
                if base != "busybox" {
                    skip_shell_flags(&words, &mut idx, &[]);
                }
            }
            "nice" => {
                idx += 1;
                skip_shell_flags(&words, &mut idx, &["-n", "--adjustment"]);
            }
            "timeout" => {
                idx += 1;
                skip_shell_flags(
                    &words,
                    &mut idx,
                    &["-k", "-s", "--kill-after", "--signal"],
                );
                // The duration operand (`5`, `1m`, `inf`) is
                // not the command.
                if idx < words.len()
                    && (words[idx].text == "inf"
                        || words[idx]
                            .text
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_digit()))
                {
                    idx += 1;
                }
            }
            "stdbuf" => {
                idx += 1;
                skip_shell_flags(
                    &words,
                    &mut idx,
                    &["-i", "-o", "-e", "--input", "--output", "--error"],
                );
            }
            _ => break,
        }
    }
    if idx >= words.len() {
        return (None, false);
    }
    let command = words[idx];
    let base = shell_basename(&command.text);
    let rest = &words[idx + 1..];

    if matches!(base, "cd" | "pushd" | "popd") {
        return (None, true);
    }
    if DELETION_COMMANDS.contains(&base) {
        let arg_flags: &[&str] = if base == "shred" {
            &["-n", "--iterations", "-s", "--size"]
        } else {
            &[]
        };
        return (deletion_operands_reason(rest, cd_seen, arg_flags), false);
    }
    match base {
        "find" => {
            for (j, word) in rest.iter().enumerate() {
                if word.text == "-delete" {
                    return (Some(DELETE_SEARCH), false);
                }
                if word.text == "-exec" || word.text == "-execdir" {
                    if let Some(exec_cmd) = rest.get(j + 1) {
                        let exec_base = shell_basename(&exec_cmd.text);
                        if DELETION_COMMANDS.contains(&exec_base) {
                            return (Some(DELETE_SEARCH), false);
                        }
                        if SHELL_COMMANDS.contains(&exec_base) {
                            if let Some(script) = shell_c_script(&rest[j + 1..]) {
                                let reason = analyze_shell(script, cd_seen, depth + 1);
                                if reason.is_some() {
                                    return (reason, false);
                                }
                            }
                        }
                    }
                }
            }
            (None, false)
        }
        "xargs" => {
            // Find the command xargs would run; its operands
            // arrive on stdin, so a deletion there never names
            // its targets in the command.
            let mut j = 0usize;
            while j < rest.len() {
                let text = rest[j].text.as_str();
                if text == "--" {
                    j += 1;
                    break;
                }
                if let Some(long) = text.strip_prefix("--") {
                    if long.contains('=') {
                        j += 1;
                    } else if matches!(
                        long,
                        "max-args"
                            | "max-procs"
                            | "delimiter"
                            | "arg-file"
                            | "eof"
                            | "max-chars"
                            | "max-lines"
                            | "replace"
                    ) {
                        j += 2;
                    } else {
                        j += 1;
                    }
                    continue;
                }
                if text.starts_with('-') && text.len() > 1 {
                    // Short flags, some taking a value attached
                    // (`-n1`, `-I{}`) or separate (`-n 1`).
                    let mut advance = 1;
                    for (k, flag) in text[1..].char_indices() {
                        if "InPdaEsL".contains(flag) {
                            if k + 1 == text.len() - 1 {
                                advance = 2; // value is the next word
                            }
                            break;
                        }
                    }
                    j += advance;
                    continue;
                }
                break;
            }
            match rest.get(j) {
                None => (None, false), // default command is echo
                Some(cmd) => {
                    let cmd_base = shell_basename(&cmd.text);
                    if DELETION_COMMANDS.contains(&cmd_base)
                        || (cmd_base == "git"
                            && matches!(
                                rest.get(j + 1).map(|w| w.text.as_str()),
                                Some("rm") | Some("clean")
                            ))
                    {
                        (Some(DELETE_STDIN), false)
                    } else if SHELL_COMMANDS.contains(&cmd_base) {
                        match shell_c_script(&rest[j..]) {
                            Some(script) => {
                                (analyze_shell(script, cd_seen, depth + 1), false)
                            }
                            None => (None, false),
                        }
                    } else {
                        (None, false)
                    }
                }
            }
        }
        "git" => {
            // Skip git's global options to the subcommand.
            let mut j = 0usize;
            while j < rest.len() {
                let text = rest[j].text.as_str();
                if matches!(
                    text,
                    "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace"
                        | "--exec-path"
                ) {
                    j += 2;
                } else if text.starts_with('-') && text.len() > 1 {
                    j += 1;
                } else {
                    break;
                }
            }
            let Some(sub) = rest.get(j) else {
                return (None, false);
            };
            let args = &rest[j + 1..];
            match sub.text.as_str() {
                "rm" => (deletion_operands_reason(args, cd_seen, &[]), false),
                "clean" => {
                    // A dry run deletes nothing. Without a
                    // pathspec, everything untracked is in
                    // scope and none of it is named.
                    let mut operands: Vec<&ShellTok> = Vec::new();
                    let mut seen_dashdash = false;
                    let mut k = 0usize;
                    while k < args.len() {
                        let word = args[k];
                        k += 1;
                        if !seen_dashdash && word.text == "--" {
                            seen_dashdash = true;
                            continue;
                        }
                        if !seen_dashdash
                            && word.text.starts_with('-')
                            && word.text.len() > 1
                        {
                            if word.text == "--dry-run"
                                || (!word.text.starts_with("--")
                                    && word.text[1..].contains('n'))
                            {
                                return (None, false);
                            }
                            if word.text == "-e" || word.text == "--exclude" {
                                k += 1; // its pattern is no pathspec
                            }
                            continue;
                        }
                        operands.push(word);
                    }
                    if operands.is_empty() {
                        return (Some(DELETE_WHOLE_TREE), false);
                    }
                    for operand in operands {
                        if let Some(reason) = operand.nonliteral_reason() {
                            return (Some(reason), false);
                        }
                        if cd_seen && !operand.text.starts_with('/') {
                            return (Some(DELETE_AFTER_CD), false);
                        }
                    }
                    (None, false)
                }
                _ => (None, false),
            }
        }
        _ if SHELL_COMMANDS.contains(&base) => match shell_c_script(&words[idx..]) {
            Some(script) => (analyze_shell(script, cd_seen, depth + 1), false),
            None => (None, false),
        },
        "eval" => {
            // `eval` runs its arguments joined; an expansion
            // among them means the command itself is not
            // literally visible.
            if rest.iter().any(|w| w.expansion) {
                return (Some(DELETE_EXPANSION), false);
            }
            let joined = rest
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            (analyze_shell(&joined, cd_seen, depth + 1), false)
        }
        _ => (None, false),
    }
}

/// Analyze a whole shell command line. `cd_seen` carries a
/// directory change from an enclosing command into a nested
/// `sh -c`; a subshell's `cd` does not leak back out.
fn analyze_shell(command: &str, cd_seen: bool, depth: usize) -> Option<&'static str> {
    if depth > 4 {
        return Some(DELETE_NESTED);
    }
    let toks = tokenize_shell(command);
    let mut cd_seen = cd_seen;
    let mut cd_stack: Vec<bool> = Vec::new();
    let mut current: Vec<ShellTok> = Vec::new();

    // Judge one simple command: substitution bodies first (they
    // execute whatever the outer command is), then the command.
    macro_rules! judge {
        () => {
            if !current.is_empty() {
                for tok in &current {
                    for inner in &tok.inner {
                        if let Some(reason) = analyze_shell(inner, cd_seen, depth + 1) {
                            return Some(reason);
                        }
                    }
                }
                let (reason, is_cd) = analyze_simple_command(&current, cd_seen, depth);
                if reason.is_some() {
                    return reason;
                }
                if is_cd {
                    cd_seen = true;
                }
                current.clear();
            }
        };
    }

    for tok in toks {
        if tok.kind == ShellTokKind::Sep {
            judge!();
            match tok.text.as_str() {
                "(" => cd_stack.push(cd_seen),
                ")" => {
                    if let Some(previous) = cd_stack.pop() {
                        cd_seen = previous;
                    }
                }
                _ => {}
            }
        } else {
            current.push(tok);
        }
    }
    judge!();
    let _ = cd_seen;
    None
}

/// Why this `bash` call's deletion target is not literally
/// visible, if it deletes anything non-literally. `argv` runs
/// without a shell, so its words are literal by construction —
/// `argv: ["rm", "-rf", "*"]` names a file called `*` — except
/// a nested shell, a search, or stdin-fed targets, which are
/// judged the same as in a command string.
fn nonliteral_deletion_reason(name: &str, input: &Value) -> Option<&'static str> {
    if name != "bash" {
        return None;
    }
    if let Some(argv) = input.get("argv").and_then(|a| a.as_array()) {
        let words: Vec<ShellTok> = argv
            .iter()
            .filter_map(|v| v.as_str())
            .map(ShellTok::literal)
            .collect();
        if words.is_empty() {
            return None;
        }
        return analyze_simple_command(&words, false, 0).0;
    }
    let command = get_str(input, "command")?;
    analyze_shell(command, false, 0)
}

// ---------------- agent instruction file boundary ----------------
//
// An instruction file (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`,
// `.cursorrules` — the names `discover.rs` loads and
// `agentfiles.rs` audits) is not ordinary project content: it
// is loaded into every future agent run in that tree, so
// writing or editing one changes the rules future agents work
// under, including agents that never saw this run. That is a
// rule change, not a file change, and standing approval given
// earlier for the human-only list cannot cover it: the human
// who opted into `--approve-all` never saw these new rules.
// So a `write`/`edit` whose target is an instruction file —
// at any depth, so `pkg/CLAUDE.md` and `.claude/CLAUDE.md`
// count, and through a symlink that resolves to one — needs a
// fresh one-attempt approval, exactly like an
// outside-workspace read: asked interactively, denied when
// nobody can be asked, never covered by standing approval.
// Shell commands that clearly write to such a file are the
// same boundary: an output redirection onto it, `tee` naming
// it, `sed -i` editing it, or `cp`/`mv` landing on it (as the
// destination, or into a destination directory under its
// instruction name). Reading one is unchanged — `cat`/`grep`/
// `head` of `CLAUDE.md`, a redirection that merely reads it,
// `cp` away from it, and mentioning its name in a quoted
// string never reach the gate. This is a text analysis of the
// command, not a shell: a write hidden inside another
// language's code, behind a variable target, an alias, or a
// script file is not seen here; the human-only list remains
// the bound for those.

/// Is `name` (a bare file name, no directories) an agent
/// instruction file? The loaded names from `discover.rs`, plus
/// `.cursorrules` from the `agentfiles.rs` audit list.
fn is_instruction_file_name(name: &str) -> bool {
    crate::discover::INSTRUCTION_FILES.contains(&name) || name == ".cursorrules"
}

/// The final component of a shell-spelled path.
fn shell_path_basename(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

/// Does this shell word literally name an instruction file as
/// its final component? An expansion or glob in the directory
/// part (`$HOME/CLAUDE.md`, `*/AGENTS.md`) still lands on that
/// exact name, so it counts; an expansion or glob in the name
/// itself (`CLAUDE.md$SUFFIX`, `CLAUDE.*`) does not clearly
/// name one, so it does not.
fn word_names_instruction_file(tok: &ShellTok) -> bool {
    is_instruction_file_name(shell_path_basename(&tok.text))
}

/// The instruction file an output redirection in this simple
/// command writes to, if any. Input redirections (`<`, `<<`,
/// `<<<`) only read and never count, and neither does a
/// descriptor duplication (`>&2`, which the tokenizer marks as
/// consuming no following word).
fn redirect_instruction_target(words_in: &[ShellTok]) -> Option<String> {
    for (i, tok) in words_in.iter().enumerate() {
        if tok.kind != ShellTokKind::Redirect || !tok.consumes_next {
            continue;
        }
        if !matches!(
            tok.text.as_str(),
            ">" | ">>" | ">|" | ">&" | ">>&" | "&>" | "&>>"
        ) {
            continue;
        }
        if let Some(target) = words_in.get(i + 1) {
            if target.kind == ShellTokKind::Word && word_names_instruction_file(target) {
                return Some(target.text.clone());
            }
        }
    }
    None
}

/// Analyze one simple command for a clear write to an agent
/// instruction file, returning the target as spelled. Wrapper
/// stripping mirrors the deletion analysis: keywords,
/// assignments, `sudo`/`env`/`timeout`-style prefixes do not
/// hide the command word.
fn simple_command_instruction_target(
    words_in: &[ShellTok],
    cwd: &Path,
    depth: usize,
) -> Option<String> {
    if let Some(target) = redirect_instruction_target(words_in) {
        return Some(target);
    }
    // Redirections and their targets are not arguments.
    let mut words: Vec<&ShellTok> = Vec::new();
    let mut skip_next = false;
    for tok in words_in {
        if skip_next {
            skip_next = false;
            continue;
        }
        if tok.kind == ShellTokKind::Redirect {
            skip_next = tok.consumes_next;
            continue;
        }
        words.push(tok);
    }

    let mut idx = 0usize;
    loop {
        if idx >= words.len() {
            return None;
        }
        let word = words[idx];
        let base = shell_basename(&word.text);
        if matches!(
            base,
            "if" | "then" | "else" | "elif" | "while" | "until" | "do" | "!" | "time"
        ) {
            idx += 1;
            continue;
        }
        if matches!(base, "for" | "case" | "select") {
            // Loop/case header: the body is a later simple
            // command and is judged there.
            return None;
        }
        if is_env_assignment(&word.text) {
            idx += 1;
            continue;
        }
        match base {
            "sudo" => {
                idx += 1;
                skip_shell_flags(
                    &words,
                    &mut idx,
                    &["-u", "-g", "-h", "-p", "-C", "-T", "-t", "--user", "--group"],
                );
            }
            "env" => {
                idx += 1;
                loop {
                    if idx >= words.len() {
                        return None;
                    }
                    let text = words[idx].text.as_str();
                    if text == "-S" || text == "--split-string" {
                        return words.get(idx + 1).and_then(|script| {
                            analyze_shell_instruction_target(&script.text, cwd, depth + 1)
                        });
                    }
                    if let Some(script) = text.strip_prefix("--split-string=") {
                        return analyze_shell_instruction_target(script, cwd, depth + 1);
                    }
                    if is_env_assignment(text) {
                        idx += 1;
                    } else if text == "-u" || text == "--unset" {
                        idx += 2;
                    } else if text.starts_with('-') && text.len() > 1 {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "command" | "builtin" => {
                // `command -v tee` prints a path; it runs
                // nothing.
                let mut j = idx + 1;
                while j < words.len() && words[j].text.starts_with('-') {
                    if words[j].text.contains('v') || words[j].text.contains('V') {
                        return None;
                    }
                    j += 1;
                }
                idx += 1;
                skip_shell_flags(&words, &mut idx, &[]);
            }
            "exec" => {
                idx += 1;
                skip_shell_flags(&words, &mut idx, &["-a"]);
            }
            "nohup" | "setsid" | "busybox" => {
                idx += 1;
                if base != "busybox" {
                    skip_shell_flags(&words, &mut idx, &[]);
                }
            }
            "nice" => {
                idx += 1;
                skip_shell_flags(&words, &mut idx, &["-n", "--adjustment"]);
            }
            "timeout" => {
                idx += 1;
                skip_shell_flags(
                    &words,
                    &mut idx,
                    &["-k", "-s", "--kill-after", "--signal"],
                );
                if idx < words.len()
                    && (words[idx].text == "inf"
                        || words[idx]
                            .text
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_digit()))
                {
                    idx += 1;
                }
            }
            "stdbuf" => {
                idx += 1;
                skip_shell_flags(
                    &words,
                    &mut idx,
                    &["-i", "-o", "-e", "--input", "--output", "--error"],
                );
            }
            _ => break,
        }
    }
    if idx >= words.len() {
        return None;
    }
    let base = shell_basename(&words[idx].text);
    let rest = &words[idx + 1..];

    match base {
        // Every `tee` operand is a file it writes.
        "tee" => {
            let mut seen_dashdash = false;
            for word in rest {
                if !seen_dashdash && word.text == "--" {
                    seen_dashdash = true;
                    continue;
                }
                if !seen_dashdash && word.text.starts_with('-') && word.text.len() > 1 {
                    continue;
                }
                if word_names_instruction_file(word) {
                    return Some(word.text.clone());
                }
            }
            None
        }
        // `sed` writes only in place (`-i`/`--in-place`); the
        // first operand is the script unless `-e`/`-f` supplied
        // it, and the remaining operands are the files edited.
        // A plain `sed 's/a/b/' CLAUDE.md` only reads.
        "sed" => {
            let mut in_place = false;
            let mut script_from_flag = false;
            let mut operands: Vec<&ShellTok> = Vec::new();
            let mut seen_dashdash = false;
            let mut i = 0usize;
            while i < rest.len() {
                let word = rest[i];
                i += 1;
                if !seen_dashdash && word.text == "--" {
                    seen_dashdash = true;
                    continue;
                }
                if !seen_dashdash && word.text.starts_with("--") {
                    if word.text == "--in-place" || word.text.starts_with("--in-place=") {
                        in_place = true;
                    } else if word.text == "--expression" || word.text == "--file" {
                        script_from_flag = true;
                        i += 1; // its value is not a file operand
                    } else if word.text.starts_with("--expression=")
                        || word.text.starts_with("--file=")
                    {
                        script_from_flag = true;
                    }
                    continue;
                }
                if !seen_dashdash && word.text.starts_with('-') && word.text.len() > 1 {
                    let cluster = &word.text[1..];
                    let mut consumed_next = false;
                    for (k, ch) in cluster.char_indices() {
                        match ch {
                            // The rest of the cluster is the
                            // optional backup suffix (`-i.bak`).
                            'i' => {
                                in_place = true;
                                break;
                            }
                            'e' | 'f' => {
                                script_from_flag = true;
                                if k + ch.len_utf8() == cluster.len() {
                                    consumed_next = true;
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                    if consumed_next {
                        i += 1;
                    }
                    continue;
                }
                operands.push(word);
            }
            if !in_place {
                return None;
            }
            let files: &[&ShellTok] = if script_from_flag {
                &operands
            } else if operands.is_empty() {
                &[]
            } else {
                &operands[1..]
            };
            files
                .iter()
                .find(|w| word_names_instruction_file(w))
                .map(|w| w.text.clone())
        }
        // `cp`/`mv` write their destination: the last operand,
        // a `-t` target directory, or a destination directory
        // (spelled with a trailing slash, or an existing
        // directory) joined with each source's name. Copying
        // *away* from an instruction file only reads it.
        "cp" | "mv" => {
            let mut operands: Vec<&ShellTok> = Vec::new();
            let mut target_dir: Option<String> = None;
            let mut seen_dashdash = false;
            let mut i = 0usize;
            while i < rest.len() {
                let word = rest[i];
                i += 1;
                if !seen_dashdash && word.text == "--" {
                    seen_dashdash = true;
                    continue;
                }
                if !seen_dashdash && word.text.starts_with("--") {
                    if let Some(value) = word.text.strip_prefix("--target-directory=") {
                        target_dir = Some(value.to_string());
                    } else if word.text == "--target-directory" {
                        target_dir = rest.get(i).map(|w| w.text.clone());
                        i += 1;
                    } else if word.text == "--suffix" {
                        i += 1; // its value is not an operand
                    }
                    continue;
                }
                if !seen_dashdash && word.text.starts_with('-') && word.text.len() > 1 {
                    let cluster = &word.text[1..];
                    let mut consumed_next = false;
                    for (k, ch) in cluster.char_indices() {
                        if ch == 't' || ch == 'S' {
                            let after = &cluster[k + ch.len_utf8()..];
                            if after.is_empty() {
                                if ch == 't' {
                                    target_dir = rest.get(i).map(|w| w.text.clone());
                                }
                                consumed_next = true;
                            } else if ch == 't' {
                                target_dir = Some(after.to_string());
                            }
                            break;
                        }
                    }
                    if consumed_next {
                        i += 1;
                    }
                    continue;
                }
                operands.push(word);
            }
            if let Some(dir) = target_dir {
                return operands
                    .iter()
                    .find(|src| word_names_instruction_file(src))
                    .map(|src| {
                        format!(
                            "{}/{}",
                            dir.trim_end_matches('/'),
                            shell_path_basename(&src.text)
                        )
                    });
            }
            if operands.len() < 2 {
                return None;
            }
            let dest = operands[operands.len() - 1];
            if word_names_instruction_file(dest) {
                return Some(dest.text.clone());
            }
            let dest_path = Path::new(&dest.text);
            let dest_abs = if dest_path.is_absolute() {
                dest_path.to_path_buf()
            } else {
                cwd.join(dest_path)
            };
            if dest.text.ends_with('/') || dest_abs.is_dir() {
                return operands[..operands.len() - 1]
                    .iter()
                    .find(|src| word_names_instruction_file(src))
                    .map(|src| {
                        format!(
                            "{}/{}",
                            dest.text.trim_end_matches('/'),
                            shell_path_basename(&src.text)
                        )
                    });
            }
            None
        }
        _ if SHELL_COMMANDS.contains(&base) => shell_c_script(&words[idx..])
            .and_then(|script| analyze_shell_instruction_target(script, cwd, depth + 1)),
        "eval" => {
            let joined = rest
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            analyze_shell_instruction_target(&joined, cwd, depth + 1)
        }
        _ => None,
    }
}

/// Analyze a whole shell command line for a clear write to an
/// agent instruction file. Substitution bodies execute whatever
/// the outer command is, so they are judged too.
fn analyze_shell_instruction_target(
    command: &str,
    cwd: &Path,
    depth: usize,
) -> Option<String> {
    if depth > 4 {
        // Too deep to inspect: fail safe only when an
        // instruction file is literally named in the text.
        for name in crate::discover::INSTRUCTION_FILES {
            if command.contains(name) {
                return Some(name.to_string());
            }
        }
        if command.contains(".cursorrules") {
            return Some(".cursorrules".to_string());
        }
        return None;
    }
    let toks = tokenize_shell(command);
    let mut current: Vec<ShellTok> = Vec::new();
    macro_rules! judge {
        () => {
            if !current.is_empty() {
                for tok in &current {
                    for inner in &tok.inner {
                        if let Some(target) =
                            analyze_shell_instruction_target(inner, cwd, depth + 1)
                        {
                            return Some(target);
                        }
                    }
                }
                if let Some(target) =
                    simple_command_instruction_target(&current, cwd, depth)
                {
                    return Some(target);
                }
                current.clear();
            }
        };
    }
    for tok in toks {
        if tok.kind == ShellTokKind::Sep {
            judge!();
        } else {
            current.push(tok);
        }
    }
    judge!();
    None
}

/// The agent instruction file this call would write, if it
/// clearly writes one: a `write`/`edit` target (at any depth,
/// or a symlink resolving to one), or a `bash` command that
/// clearly writes to one (redirection, `tee`, `sed -i`,
/// `cp`/`mv` destination). Reads and ordinary file writes
/// return `None` and keep their existing behaviour. `argv`
/// runs without a shell, so its words are judged as one simple
/// command with no redirections.
fn instruction_file_write_target(
    ctx: &ToolContext,
    name: &str,
    input: &Value,
) -> Option<String> {
    match name {
        "write" | "edit" => {
            let path_str = get_str(input, "path")?;
            if path_str.trim().is_empty() {
                return None;
            }
            let abs = resolve(ctx, path_str);
            if abs
                .file_name()
                .is_some_and(|n| is_instruction_file_name(&n.to_string_lossy()))
            {
                return Some(abs.display().to_string());
            }
            // A symlink whose target is an instruction file:
            // the write lands on the rules, whatever the link
            // is called.
            if let Ok(canon) = std::fs::canonicalize(&abs) {
                if canon
                    .file_name()
                    .is_some_and(|n| is_instruction_file_name(&n.to_string_lossy()))
                {
                    return Some(format!(
                        "{} (resolves to {})",
                        abs.display(),
                        canon.display()
                    ));
                }
            }
            None
        }
        "bash" => {
            if let Some(argv) = input.get("argv").and_then(|a| a.as_array()) {
                let words: Vec<ShellTok> = argv
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(ShellTok::literal)
                    .collect();
                if words.is_empty() {
                    return None;
                }
                return simple_command_instruction_target(&words, &ctx.cwd, 0);
            }
            let command = get_str(input, "command")?;
            analyze_shell_instruction_target(command, &ctx.cwd, 0)
        }
        _ => None,
    }
}

// ---------------- bash ----------------

/// Environment defaults for pipe-backed shell commands (the `bash`
/// tool, lifecycle hooks). Their stdout/stderr are pipes and stdin
/// is closed, so the environment should say so instead of
/// inheriting a terminal's: no colour codes or progress-bar
/// redraws in captured output, and no credential prompt, editor,
/// or pager opening on a stream nobody can answer — those hang
/// until the timeout instead of failing fast.
///
/// `TERM`/`NO_COLOR` describe the pipe itself, so they are set
/// outright (a `TERM` inherited from the launching terminal would
/// be a lie about the captured stream). The prompt/editor/pager
/// variables are only defaulted when the user has not set them:
/// a value already in the environment is a deliberate choice and
/// wins. A per-call `env` entry on the `bash` tool, and an
/// assignment inside the command itself, win over all of these.
pub fn noninteractive_env_defaults() -> Vec<(&'static str, &'static str)> {
    noninteractive_env_defaults_with(|key| std::env::var_os(key).is_some())
}

fn noninteractive_env_defaults_with(
    is_set: impl Fn(&str) -> bool,
) -> Vec<(&'static str, &'static str)> {
    let mut defaults = vec![("TERM", "dumb"), ("NO_COLOR", "1")];
    for (key, value) in [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_EDITOR", "false"),
        ("GIT_SEQUENCE_EDITOR", "false"),
        ("GIT_PAGER", "cat"),
        ("PAGER", "cat"),
    ] {
        if !is_set(key) {
            defaults.push((key, value));
        }
    }
    defaults
}

/// Per-call `env` overrides for the `bash` tool: an object of
/// string values to set, `null` to remove a variable. Anything
/// else is an error the caller sees, never silently ignored —
/// a mistyped override that quietly did nothing would leave the
/// model believing the command ran under an environment it did
/// not.
fn parse_env_overrides(input: &Value) -> Result<Vec<(String, Option<String>)>, String> {
    let Some(env) = input.get("env") else {
        return Ok(Vec::new());
    };
    let Some(map) = env.as_object() else {
        return Err("bash: `env` must be an object of string values (null removes a variable)".to_string());
    };
    let mut overrides = Vec::with_capacity(map.len());
    for (key, value) in map {
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            return Err(format!("bash: invalid env variable name '{key}'"));
        }
        match value {
            Value::String(s) => overrides.push((key.clone(), Some(s.clone()))),
            Value::Null => overrides.push((key.clone(), None)),
            _ => {
                return Err(format!(
                    "bash: env value for '{key}' must be a string or null"
                ))
            }
        }
    }
    Ok(overrides)
}

pub struct BashTool;

#[async_trait]
impl Tool for BashTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "bash".to_string(),
            description: "Run a shell command in the working directory; return combined stdout+stderr and exit code. Prefer argv (no shell); command runs under `bash -c`. Timeout default 120s. Non-interactive: stdin closed, TERM=dumb, NO_COLOR=1, no prompts/editors/pagers; `env` overrides per call. Long output is truncated from the middle. A deletion whose target is not literally visible (glob, variable, substitution, search/stdin-selected, relative after cd) needs fresh human approval for that attempt; --approve-all does not cover it — name exact literal targets to keep existing behaviour. Writing an agent instruction file (CLAUDE.md, AGENTS.md, GEMINI.md, .cursorrules at any depth) by redirection, tee, sed -i, or a cp/mv destination needs fresh human approval for that attempt; --approve-all does not cover it. Reading one is unchanged.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command (bash -c). Mutually exclusive with argv."},
                    "argv": {"type": "array", "items": {"type": "string"}, "description": "Argument vector executed directly, no shell."},
                    "timeout_secs": {"type": "integer", "description": "Timeout override in seconds."},
                    "env": {"type": "object", "description": "Env overrides: string sets, null removes.", "additionalProperties": {"type": ["string", "null"]}}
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
        let (program, args): (String, Vec<String>) =
            if let Some(argv) = input.get("argv").and_then(|a| a.as_array()) {
                let parts: Vec<String> = argv
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                if parts.is_empty() {
                    return ToolOutput::err("bash: argv must not be empty");
                }
                (parts[0].clone(), parts[1..].to_vec())
            } else if let Some(command) = get_str(input, "command") {
                (
                    "bash".to_string(),
                    vec!["-c".to_string(), command.to_string()],
                )
            } else {
                return ToolOutput::err("bash: provide either `command` or `argv`");
            };
        let env_overrides = match parse_env_overrides(input) {
            Ok(overrides) => overrides,
            Err(e) => return ToolOutput::err(e),
        };
        // OS sandbox: wrap the command when a policy is active.
        // A wrap error is fail-closed — the command does not run.
        let (program, args) = match ctx.sandbox.wrap(&ctx.cwd, &program, &args) {
            Ok(wrapped) => wrapped,
            Err(e) => return ToolOutput::err(format!("bash: {e}")),
        };
        let mut cmd = tokio::process::Command::new(&program);
        cmd.args(&args);
        // Non-interactive by default (see
        // `noninteractive_env_defaults`): stdin closed outright,
        // environment describing the pipe, per-call `env`
        // overrides applied last so they win. The environment is
        // set on the (possibly sandbox-wrapped) child and passes
        // through the wrapper to the command.
        for (key, value) in noninteractive_env_defaults() {
            cmd.env(key, value);
        }
        for (key, value) in &env_overrides {
            match value {
                Some(v) => {
                    cmd.env(key, v);
                }
                None => {
                    cmd.env_remove(key);
                }
            }
        }
        cmd.current_dir(&ctx.cwd)
            .stdin(std::process::Stdio::null())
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

// ---------------- bounded file intake ----------------

/// Most bytes `read`/`grep` will scan in one file. Past this the
/// scan stops and the result says so; the rest of the file is
/// unknown, never silently treated as absent.
pub const MAX_FILE_SCAN_BYTES: u64 = 8 * 1024 * 1024;
/// Most bytes kept from any one line. The remainder of a longer
/// line is counted while it is discarded, so the truncation
/// marker can name the line's true size when the line ends
/// inside the scan budget.
pub const MAX_LINE_KEEP_BYTES: usize = 4096;
/// Most lines one `read` returns, whatever `limit` asks for.
pub const MAX_READ_LINES: usize = 2000;
/// `grep` budgets across the whole search, so a huge tree cannot
/// turn one call into an unbounded walk-and-scan.
pub const MAX_GREP_FILES: usize = 10_000;
pub const MAX_GREP_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

/// One line as the bounded scanner saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedLine {
    /// 1-based line number.
    pub number: usize,
    /// The kept prefix, lossily decoded. At most
    /// [`MAX_LINE_KEEP_BYTES`] bytes of the line produced it.
    pub text: String,
    /// Bytes in the line (excluding the newline) seen so far.
    /// Exact when `complete`, a lower bound when the scan budget
    /// stopped mid-line.
    pub total_bytes: u64,
    /// The kept prefix is shorter than the line.
    pub truncated: bool,
    /// The line's ending was seen (newline or end of file).
    /// False only when the scan budget stopped inside the line.
    pub complete: bool,
    /// A NUL byte appeared in the line as scanned.
    pub has_nul: bool,
}

/// How a bounded scan ended. `reached_eof` and `scan_capped` are
/// kept apart so callers never report "not there" for "not
/// looked": a capped scan knows nothing about what follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundedScan {
    pub lines_seen: usize,
    pub bytes_scanned: u64,
    pub reached_eof: bool,
    pub scan_capped: bool,
}

/// Scan `reader` line by line, linearly, in fixed-size chunks.
///
/// At most `max_scan_bytes` are read and at most
/// `max_line_bytes` of any line are kept; the rest of a long
/// line is counted and discarded as it streams past, so memory
/// stays bounded by the chunk plus one kept prefix however the
/// input is shaped — in particular a single line with no
/// newline at all. `on_line` returns false to stop early (the
/// scan then reports neither EOF nor capped: it stopped because
/// the caller had enough).
pub fn scan_bounded_lines<R: std::io::Read>(
    reader: R,
    max_scan_bytes: u64,
    max_line_bytes: usize,
    mut on_line: impl FnMut(&BoundedLine) -> bool,
) -> std::io::Result<BoundedScan> {
    use std::io::Read as _;
    // One byte past the budget, so "exactly at the budget and
    // done" (EOF) stays distinguishable from "more was coming".
    let mut limited = reader.take(max_scan_bytes.saturating_add(1));
    let mut chunk = [0u8; 8192];
    let mut kept: Vec<u8> = Vec::new();
    let mut line_bytes: u64 = 0;
    let mut has_nul = false;
    let mut prev_was_cr = false;
    let mut scan = BoundedScan {
        lines_seen: 0,
        bytes_scanned: 0,
        reached_eof: false,
        scan_capped: false,
    };
    // Emit the line accumulated so far. Returns the callback's
    // continue/stop answer.
    macro_rules! emit {
        ($complete:expr) => {{
            let mut total = std::mem::replace(&mut line_bytes, 0);
            let line_has_nul = std::mem::replace(&mut has_nul, false);
            let line_prev_was_cr = std::mem::replace(&mut prev_was_cr, false);
            let mut text_bytes: &[u8] = &kept;
            if $complete && line_prev_was_cr {
                // `str::lines` semantics: a trailing \r is part
                // of the line ending, not the line.
                total = total.saturating_sub(1);
                if text_bytes.last() == Some(&b'\r') {
                    text_bytes = &text_bytes[..text_bytes.len() - 1];
                }
            }
            scan.lines_seen += 1;
            let line = BoundedLine {
                number: scan.lines_seen,
                text: String::from_utf8_lossy(text_bytes).into_owned(),
                total_bytes: total,
                truncated: total > text_bytes.len() as u64,
                complete: $complete,
                has_nul: line_has_nul,
            };
            kept.clear();
            on_line(&line)
        }};
    }
    loop {
        let n = limited.read(&mut chunk)?;
        if n == 0 {
            scan.reached_eof = true;
            // A final line with no trailing newline still counts;
            // a file ending in a newline has no extra empty line.
            if line_bytes > 0 {
                let _ = emit!(true);
            }
            return Ok(scan);
        }
        for &b in &chunk[..n] {
            if scan.bytes_scanned >= max_scan_bytes {
                scan.scan_capped = true;
                // The partial line is reported as incomplete so
                // callers can show its kept prefix honestly
                // instead of dropping it or inventing its end.
                if line_bytes > 0 {
                    let _ = emit!(false);
                }
                return Ok(scan);
            }
            scan.bytes_scanned += 1;
            if b == b'\n' {
                if !emit!(true) {
                    return Ok(scan);
                }
            } else {
                line_bytes += 1;
                if b == 0 {
                    has_nul = true;
                }
                prev_was_cr = b == b'\r';
                if kept.len() < max_line_bytes {
                    kept.push(b);
                }
            }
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
            description: "Read a text file, optionally a line range (offset is 1-based). Bounded scan: long lines/files are truncated with a marker. A path outside the working directory needs fresh human approval for that attempt; --approve-all does not cover it.".to_string(),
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
        let offset = input
            .get("offset")
            .and_then(|v| v.as_u64())
            .unwrap_or(1)
            .max(1) as usize;
        let asked_limit = input
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(MAX_READ_LINES as u64) as usize;
        let limit = asked_limit.min(MAX_READ_LINES);
        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) => return ToolOutput::err(format!("read: {}: {e}", path.display())),
        };
        if limit == 0 {
            return ToolOutput::ok("");
        }
        let mut out: Vec<String> = Vec::new();
        let mut binary = false;
        let scan = scan_bounded_lines(file, MAX_FILE_SCAN_BYTES, MAX_LINE_KEEP_BYTES, |line| {
            if line.number < offset {
                return true;
            }
            if line.has_nul {
                binary = true;
                return false;
            }
            let mut text = format!("{}\t{}", line.number, line.text);
            if line.truncated {
                if line.complete {
                    text.push_str(&format!(
                        " [line truncated: kept the first {MAX_LINE_KEEP_BYTES} of {} bytes]",
                        line.total_bytes
                    ));
                } else {
                    text.push_str(&format!(
                        " [line truncated: kept the first {MAX_LINE_KEEP_BYTES} bytes; the line is at least {} bytes and continues past the scan budget]",
                        line.total_bytes
                    ));
                }
            }
            out.push(text);
            out.len() < limit
        });
        let scan = match scan {
            Ok(s) => s,
            Err(e) => return ToolOutput::err(format!("read: {}: {e}", path.display())),
        };
        if binary {
            return ToolOutput::err(format!(
                "read: {}: binary content (NUL byte) in the requested range; not returned as text",
                path.display()
            ));
        }
        if out.is_empty() && scan.reached_eof && scan.lines_seen > 0 && offset > scan.lines_seen {
            return ToolOutput::err(format!(
                "read: offset {offset} is beyond end of file ({} lines)",
                scan.lines_seen
            ));
        }
        if out.is_empty() && scan.scan_capped {
            return ToolOutput::err(format!(
                "read: offset {offset} was not reached within the {MAX_FILE_SCAN_BYTES}-byte scan budget ({} lines scanned); the file continues past the budget, so this is not end of file",
                scan.lines_seen
            ));
        }
        if asked_limit > limit {
            out.push(format!(
                "[limit capped at {MAX_READ_LINES} lines; {asked_limit} were asked for]"
            ));
        }
        if scan.scan_capped && out.len() < limit {
            out.push(format!(
                "[scan stopped at the {MAX_FILE_SCAN_BYTES}-byte budget after {} lines; the file continues and the rest was not read]",
                scan.lines_seen
            ));
        }
        ToolOutput::ok(out.join("\n"))
    }
}

// ---------------- write ----------------

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "write".to_string(),
            description: "Write a text file, creating parent directories. Overwrites existing content. Writing an agent instruction file (CLAUDE.md, AGENTS.md, GEMINI.md, .cursorrules at any depth) changes the rules future agents work under and needs fresh human approval for that attempt; --approve-all does not cover it.".to_string(),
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
            description: "Replace an exact text match in a file. The match must be unique unless replace_all is true. Editing an agent instruction file (CLAUDE.md, AGENTS.md, GEMINI.md, .cursorrules at any depth) changes the rules future agents work under and needs fresh human approval for that attempt; --approve-all does not cover it.".to_string(),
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
            description: "Search file contents with a regular expression. Returns matching lines as path:line:text. Skips .git and target directories and binary files. Bounded scan: incomplete coverage is marked. A path outside the working directory needs fresh human approval for that attempt; --approve-all does not cover it.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string", "description": "File or directory (default: working directory)"},
                    "glob": {"type": "string", "description": "Only files whose name matches this glob, e.g. *.rs (at most 1024 bytes)"},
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
        if let Some(e) = glob_pattern_error("grep", glob) {
            return ToolOutput::err(e);
        }
        let max = input
            .get("max_results")
            .and_then(|v| v.as_u64())
            .unwrap_or(100) as usize;
        let mut files = Vec::new();
        collect_files(&root, &mut files);
        let mut hits = Vec::new();
        // Incomplete-coverage bookkeeping: a bounded scan must
        // never report "no matches" as if it had seen everything.
        let mut capped_files = 0usize;
        let mut truncated_lines = 0usize;
        let mut files_scanned = 0usize;
        let mut total_bytes: u64 = 0;
        let mut budget_stopped = false;
        for f in &files {
            if hits.len() >= max {
                break;
            }
            if !glob.is_empty() {
                let name = f
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if !glob_match(glob, &name) {
                    continue;
                }
            }
            if files_scanned >= MAX_GREP_FILES || total_bytes >= MAX_GREP_TOTAL_BYTES {
                budget_stopped = true;
                break;
            }
            let Ok(file) = std::fs::File::open(f) else {
                continue;
            };
            files_scanned += 1;
            let remaining = MAX_GREP_TOTAL_BYTES - total_bytes;
            let per_file = MAX_FILE_SCAN_BYTES.min(remaining);
            let mut file_hits: Vec<String> = Vec::new();
            let mut binary = false;
            let scan = scan_bounded_lines(file, per_file, MAX_LINE_KEEP_BYTES, |line| {
                if line.has_nul {
                    binary = true;
                    return false;
                }
                if line.truncated {
                    truncated_lines += 1;
                }
                // Matching runs on the kept prefix only; a match
                // hiding past it in a truncated line is exactly
                // what the incomplete-scan note below covers.
                if re.is_match(&line.text) {
                    let mut shown = line.text.trim().to_string();
                    if line.truncated {
                        shown.push_str(&format!(
                            " [line truncated: kept the first {MAX_LINE_KEEP_BYTES} of {} bytes]",
                            line.total_bytes
                        ));
                    }
                    file_hits.push(format!("{}:{}:{}", f.display(), line.number, shown));
                }
                hits.len() + file_hits.len() < max
            });
            if let Ok(scan) = scan {
                total_bytes += scan.bytes_scanned;
                if scan.scan_capped {
                    capped_files += 1;
                }
            }
            // A binary file contributes nothing, including hits
            // found before the NUL — same as the whole-file check
            // this replaced, within the scanned budget.
            if !binary {
                hits.extend(file_hits);
            }
        }
        let mut notes: Vec<String> = Vec::new();
        if capped_files > 0 {
            notes.push(format!(
                "{capped_files} file(s) hit the {MAX_FILE_SCAN_BYTES}-byte per-file scan budget"
            ));
        }
        if truncated_lines > 0 {
            notes.push(format!(
                "{truncated_lines} line(s) longer than {MAX_LINE_KEEP_BYTES} bytes were matched on their kept prefix only"
            ));
        }
        if budget_stopped {
            notes.push(format!(
                "search stopped at its budget ({MAX_GREP_FILES} files / {MAX_GREP_TOTAL_BYTES} bytes) with files unscanned"
            ));
        }
        let incomplete = if notes.is_empty() {
            String::new()
        } else {
            format!("\n[scan incomplete: {}]", notes.join("; "))
        };
        if hits.is_empty() {
            ToolOutput::ok(format!("no matches{incomplete}"))
        } else {
            ToolOutput::ok(format!(
                "{} match(es)\n{}{incomplete}",
                hits.len(),
                hits.join("\n")
            ))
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
            description: "Find files matching a glob pattern (supports *, ?, **; at most 1024 bytes), relative to the working directory.".to_string(),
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
        if let Some(e) = glob_pattern_error("glob", &pattern) {
            return ToolOutput::err(e);
        }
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

/// Longest glob pattern the tools accept, in bytes. Patterns are
/// model-supplied input at a boundary (the `glob` tool, `grep`'s
/// file filter, declared write-scope entries), so their size is
/// bounded like every other intake: past this, matching refuses
/// (fails closed) and the tools name the limit instead of
/// silently matching nothing. Real patterns are tens of bytes;
/// 1 KiB is generous headroom, not a working constraint.
pub const MAX_GLOB_PATTERN_BYTES: usize = 1024;

/// Longest path a glob is matched against, in bytes. Paths come
/// from the filesystem or git, but the bound keeps the matcher's
/// work proportional to a known ceiling whatever it is handed;
/// past it, matching fails closed.
pub const MAX_GLOB_PATH_BYTES: usize = 4096;

/// The refusal for an over-limit glob pattern, naming the tool,
/// the size, and the limit — counts only, never the pattern
/// itself. `None` when the pattern is within bounds.
fn glob_pattern_error(tool: &str, pattern: &str) -> Option<String> {
    (pattern.len() > MAX_GLOB_PATTERN_BYTES).then(|| {
        format!(
            "{tool}: glob pattern is {} bytes, over the {MAX_GLOB_PATTERN_BYTES}-byte limit; shorten the pattern",
            pattern.len()
        )
    })
}

/// Glob matching with `*`, `?`, and `**` (matches across `/`;
/// `**/` also collapses, so `**/x` matches `x`).
///
/// Matching is boundary code, so it is bounded three ways: the
/// pattern and path lengths are capped ([`MAX_GLOB_PATTERN_BYTES`],
/// [`MAX_GLOB_PATH_BYTES`]; over either, the answer is `false`),
/// the algorithm is iterative (no recursion depth for a long
/// pattern to exhaust), and its work is proportional to
/// pattern × path. The naive recursive matcher this replaced
/// re-tried every split at every `*`, so a pattern like
/// `*a*a*a*…b` against a long run of `a`s took time exponential
/// in the number of stars — a model-supplied pattern could hang
/// the harness on a file listing. Here each (pattern position,
/// path position) pair is decided once, from the end backwards:
/// a row per pattern position, kept in a four-row ring because a
/// row only ever reads the next three (`*` reads one ahead, `**`
/// two, `**/` three), and a star's "any split works" question is
/// answered with prefix counts over the row it reads instead of
/// a scan per split.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let p = pattern.as_bytes();
    let s = path.as_bytes();
    if p.len() > MAX_GLOB_PATTERN_BYTES || s.len() > MAX_GLOB_PATH_BYTES {
        return false;
    }
    let width = s.len() + 1;
    // slash_limit[si]: the furthest a single `*` starting at si
    // may reach — the first `/` at or after si, or the end.
    let mut slash_limit = vec![s.len(); width];
    for si in (0..s.len()).rev() {
        slash_limit[si] = if s[si] == b'/' { si } else { slash_limit[si + 1] };
    }
    // rows[pi % 4][si]: does p[pi..] match s[si..]? The base row
    // (empty pattern) matches only the empty path.
    let mut rows = vec![vec![false; width]; 4];
    rows[p.len() % 4][s.len()] = true;
    for pi in (0..p.len()).rev() {
        let mut row = vec![false; width];
        if p[pi] == b'*' {
            let (rest, slash_bounded) = if pi + 1 < p.len() && p[pi + 1] == b'*' {
                // `**` matches any run including '/'; `**/`
                // collapses, skipping the slash as well.
                let rest = if pi + 2 < p.len() && p[pi + 2] == b'/' {
                    pi + 3
                } else {
                    pi + 2
                };
                (rest, false)
            } else {
                // `*` matches any run except '/'.
                (pi + 1, true)
            };
            // Prefix counts over the row this star reads, so
            // "does the rest match at any split in range" is a
            // subtraction, not a rescan.
            let target = &rows[rest % 4];
            let mut prefix = vec![0usize; width + 1];
            for i in 0..width {
                prefix[i + 1] = prefix[i] + usize::from(target[i]);
            }
            for si in 0..width {
                let end = if slash_bounded { slash_limit[si] } else { s.len() };
                row[si] = prefix[end + 1] > prefix[si];
            }
        } else {
            let next = &rows[(pi + 1) % 4];
            for si in 0..s.len() {
                row[si] = (p[pi] == b'?' || p[pi] == s[si]) && next[si + 1];
            }
        }
        rows[pi % 4] = row;
    }
    rows[0][0]
}

/// Cap a tool result to the configured character budget, marking the
/// truncation honestly (never silently).
///
/// Over-budget results are truncated from the *middle*: the first
/// half of the budget and the last half survive, because the end of
/// a long output (the error, the summary line, the exit status) is
/// usually the part that matters and head-only truncation threw it
/// away. One marker stands where the middle was, naming how much
/// was omitted and what was kept. There is no full-output store
/// behind this — the omitted middle is not saved anywhere, and the
/// marker says so rather than pointing at a file that does not
/// exist; seeing it means re-running with narrower output. Counts
/// are characters, and the cuts land on character boundaries.
pub fn cap_result(content: &str, max_chars: usize) -> String {
    let total = content.chars().count();
    if total <= max_chars {
        return content.to_string();
    }
    let head_chars = max_chars / 2;
    let tail_chars = max_chars - head_chars;
    let head: String = content.chars().take(head_chars).collect();
    let tail: String = content.chars().skip(total - tail_chars).collect();
    format!(
        "{head}\n[truncated from the middle: result exceeded the {max_chars}-character budget; \
         {} of {total} characters omitted (kept the first {head_chars} and last {tail_chars}); \
         the omitted middle is not saved anywhere]\n{tail}",
        total - max_chars
    )
}

pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
    pub human_only: Vec<String>,
    pub gate: Arc<dyn ApprovalGate>,
    pub result_max_chars: usize,
    /// Declared file ownership (surgical scope): when set,
    /// `write`/`edit` calls whose target — resolved against the
    /// working directory and lexically normalized, so `..`
    /// traversal cannot slip past — matches none of the patterns
    /// are refused before they run. `None` = no scope declared,
    /// writes bounded only by the gate. The post-hoc surgical
    /// partition remains as the sensor over the same patterns.
    pub write_scope: Option<Vec<String>>,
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
                Arc::new(BashTool),
                Arc::new(ReadTool),
                Arc::new(WriteTool),
                Arc::new(EditTool),
                Arc::new(GrepTool),
                Arc::new(GlobTool),
                Arc::new(LsTool),
            ],
            human_only: default_human_only(),
            gate,
            result_max_chars: 12_000,
            write_scope: None,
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
        self.tools.push(Arc::from(tool));
    }

    /// A copy of this registry — same tools (shared), same gate,
    /// same budgets — with a declared write scope enforced (see
    /// `write_scope`). Used where one phase of a larger flow runs
    /// under declared ownership (orchestrate's build) while the
    /// rest of the flow keeps the unscoped registry.
    pub fn clone_with_scope(&self, scope: Vec<String>) -> ToolRegistry {
        ToolRegistry {
            tools: self.tools.clone(),
            human_only: self.human_only.clone(),
            gate: self.gate.clone(),
            result_max_chars: self.result_max_chars,
            write_scope: Some(scope),
            external_names: self.external_names.clone(),
        }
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

    /// The exact scope of one gated attempt, as this registry
    /// can honestly state it. The sandbox wraps shell commands
    /// only, so for any other tool the request says so plainly
    /// instead of implying the policy bounds it.
    fn approval_request(
        &self,
        ctx: &ToolContext,
        name: &str,
        subject: String,
        pattern: String,
        standing_approval_allowed: bool,
    ) -> ApprovalRequest {
        let sandbox = if name == "bash" {
            ctx.sandbox.approval_description()
        } else {
            format!(
                "not applied to the '{name}' tool — the OS sandbox wraps shell commands only (policy: {}); this tool runs outside it",
                ctx.sandbox.describe()
            )
        };
        ApprovalRequest {
            tool: name.to_string(),
            subject,
            pattern,
            cwd: Some(ctx.cwd.clone()),
            sandbox: Some(sandbox),
            write_scope: match &self.write_scope {
                Some(patterns) => ApprovalWriteScope::Declared(patterns.clone()),
                None => ApprovalWriteScope::Undeclared,
            },
            standing_approval_allowed,
        }
    }

    pub async fn execute(&self, ctx: &ToolContext, name: &str, input: &Value) -> ToolOutput {
        let tool = match self.tools.iter().find(|t| t.def().name == name) {
            Some(t) => t,
            None => return ToolOutput::err(format!("unknown tool '{name}'")),
        };
        // Reads outside the workspace are a boundary of their
        // own, checked before (and stricter than) the
        // human-only list: the target must be approved fresh
        // for this one attempt, and standing approval
        // (--approve-all) does not cover it. Inside-workspace
        // reads never reach the gate. One decision covers the
        // call — an outside read that also matched a
        // human-only pattern is not asked about twice.
        if let Some(target) = outside_workspace_read_target(ctx, name, input) {
            let subject = if name == "grep" {
                format!(
                    "grep: pattern '{}' in {}",
                    get_str(input, "pattern").unwrap_or(""),
                    target.display()
                )
            } else {
                format!("read: {}", target.display())
            };
            let request = self.approval_request(
                ctx,
                name,
                subject,
                "outside-workspace read (boundary rule, not the human-only list)"
                    .to_string(),
                false,
            );
            if let Some(reason) = request.unestablished_reason() {
                return ToolOutput::err(format!(
                    "outside-workspace read blocked: the approval scope cannot be established ({reason}), so there is nothing exact for a human to approve. It was not executed."
                ));
            }
            // Consulted fresh for this attempt; no approval is
            // cached, so an identical retry asks again.
            if let Approval::Deny(reason) = self.gate.approve(&request) {
                return ToolOutput::err(format!(
                    "outside-workspace read blocked: '{}' is outside the working directory '{}'. Reading outside the workspace needs a fresh human approval for this one attempt — standing approval (--approve-all) does not cover it, and non-interactive runs deny by default. Approval denied: {}. It was not executed; work inside the workspace, or have the human approve this exact read.",
                    target.display(),
                    ctx.cwd.display(),
                    reason.describe()
                ));
            }
        } else if let Some(reason) = nonliteral_deletion_reason(name, input) {
            // A deletion whose target is not literally visible
            // is a boundary of its own, stricter than the
            // human-only list: standing approval was given
            // without seeing what this command will actually
            // delete, so it cannot cover it. One fresh decision
            // covers the call — a non-literal deletion that also
            // matches a human-only pattern is not asked about
            // twice. Literal-target deletions never reach here
            // and keep their existing behaviour.
            let subject = tool.gate_subject(input);
            let request = self.approval_request(
                ctx,
                name,
                subject.clone(),
                format!(
                    "deletion target not literally visible: {reason} (boundary rule, not the human-only list)"
                ),
                false,
            );
            if let Some(unestablished) = request.unestablished_reason() {
                return ToolOutput::err(format!(
                    "non-literal deletion blocked: the approval scope cannot be established ({unestablished}), so there is nothing exact for a human to approve. It was not executed."
                ));
            }
            // Consulted fresh for this attempt; no approval is
            // cached, so an identical retry asks again.
            if let Approval::Deny(denial) = self.gate.approve(&request) {
                return ToolOutput::err(format!(
                    "non-literal deletion blocked: '{subject}' deletes a target that is not literally visible ({reason}). This needs a fresh human approval for this one attempt — standing approval (--approve-all) does not cover it, and non-interactive runs deny by default. Approval denied: {}. It was not executed; name the exact target(s) literally, or have the human approve this exact command.",
                    denial.describe()
                ));
            }
        } else if let Some(target) = instruction_file_write_target(ctx, name, input) {
            // Writing an agent instruction file is a rule
            // change, stricter than the human-only list:
            // standing approval was given without seeing the
            // new rules future agents would work under, so it
            // cannot cover this. One fresh decision covers the
            // call — an instruction-file write that also
            // matches a human-only pattern is not asked about
            // twice. Reads and ordinary writes never reach
            // here and keep their existing behaviour.
            let subject = tool.gate_subject(input);
            let request = self.approval_request(
                ctx,
                name,
                subject,
                format!(
                    "agent instruction file write: {target} (boundary rule, not the human-only list)"
                ),
                false,
            );
            if let Some(unestablished) = request.unestablished_reason() {
                return ToolOutput::err(format!(
                    "instruction file write blocked: the approval scope cannot be established ({unestablished}), so there is nothing exact for a human to approve. It was not executed."
                ));
            }
            // Consulted fresh for this attempt; no approval is
            // cached, so an identical retry asks again.
            if let Approval::Deny(denial) = self.gate.approve(&request) {
                return ToolOutput::err(format!(
                    "instruction file write blocked: '{target}' is an agent instruction file — writing it changes the rules future agents in this tree work under, so it is a rule change, not an ordinary file change. This needs a fresh human approval for this one attempt — standing approval (--approve-all) does not cover it, and non-interactive runs deny by default. Approval denied: {}. It was not executed; have the human approve this exact change, or make the rule change themselves.",
                    denial.describe()
                ));
            }
        } else if let Some(pat) = self.human_only_match(name, input) {
            let subject = tool.gate_subject(input);
            let request =
                self.approval_request(ctx, name, subject.clone(), pat.clone(), true);
            if let Some(reason) = request.unestablished_reason() {
                return ToolOutput::err(format!(
                    "human-only action blocked: the approval scope cannot be established ({reason}), so there is nothing exact for a human to approve. It was not executed."
                ));
            }
            // Consulted fresh for this attempt; no approval is
            // cached, so an identical retry asks again.
            match self.gate.approve(&request) {
                Approval::Allow => {}
                Approval::Deny(reason) => {
                    return ToolOutput::err(format!(
                        "human-only action blocked: '{subject}' matches human-only pattern '{pat}'. This action needs a human; approval denied: {}. It was not executed.",
                        reason.describe()
                    ));
                }
            }
        }
        // File-mutating built-ins: enforce the declared write
        // scope, then snapshot the target into the open checkpoint
        // — in that order, so a refused write leaves no snapshot
        // noise and an allowed write is always rewound-able.
        if name == "write" || name == "edit" {
            if let Some(path_str) = get_str(input, "path") {
                let abs = resolve(ctx, path_str);
                if let Some(scope) = &self.write_scope {
                    let rel = relative_to(&ctx.cwd, &abs);
                    let in_scope = rel
                        .as_deref()
                        .is_some_and(|r| {
                            scope.iter().any(|p| crate::surgical::owned_match(r, p))
                        });
                    if !in_scope {
                        return ToolOutput::err(format!(
                            "out-of-scope write blocked: '{}' is not in the declared ownership [{}]. The scope is enforced, not advisory — write inside it, or have the human widen it.",
                            rel.as_deref().unwrap_or(path_str),
                            scope.join(", ")
                        ));
                    }
                }
                if let Some(store) = &ctx.checkpoints {
                    if let Ok(mut store) = store.lock() {
                        // Best-effort: a snapshot failure must not
                        // fail the edit (the manifest records what
                        // it could not capture at restore time).
                        let _ = store.snapshot(&abs);
                    }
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
        // `**/` collapses: it also matches with no directory.
        assert!(glob_match("**/*.md", "x.md"));
        assert!(glob_match("src/**/*.rs", "src/lib.rs"));
        assert!(glob_match("", ""));
        assert!(!glob_match("", "a"));
        assert!(glob_match("?", "a"));
        assert!(glob_match("?", "/"));
        assert!(glob_match("**", "a/b/c"));
        assert!(glob_match("*", ""));
        assert!(!glob_match("*", "a/b"));
    }

    /// The bounded matcher must agree with the naive recursive
    /// semantics it replaced on every small pattern/path pair —
    /// the speedup must not change what matches.
    #[test]
    fn glob_matching_agrees_with_naive_semantics() {
        fn naive(p: &[u8], s: &[u8]) -> bool {
            if p.is_empty() {
                return s.is_empty();
            }
            if p[0] == b'*' {
                if p.len() >= 2 && p[1] == b'*' {
                    let rest = if p.len() >= 3 && p[2] == b'/' { &p[3..] } else { &p[2..] };
                    return (0..=s.len()).any(|i| naive(rest, &s[i..]));
                }
                for i in 0..=s.len() {
                    if i > 0 && s[i - 1] == b'/' {
                        break;
                    }
                    if naive(&p[1..], &s[i..]) {
                        return true;
                    }
                }
                return false;
            }
            !s.is_empty() && (p[0] == b'?' || p[0] == s[0]) && naive(&p[1..], &s[1..])
        }
        fn all(alphabet: &[u8], max_len: usize) -> Vec<Vec<u8>> {
            let mut out = vec![Vec::new()];
            let mut frontier = vec![Vec::new()];
            for _ in 0..max_len {
                let mut next = Vec::new();
                for base in &frontier {
                    for &c in alphabet {
                        let mut v = base.clone();
                        v.push(c);
                        next.push(v);
                    }
                }
                out.extend(next.iter().cloned());
                frontier = next;
            }
            out
        }
        let patterns = all(b"ab/*?", 4);
        let paths = all(b"ab/", 4);
        for p in &patterns {
            for s in &paths {
                let (p, s) = (std::str::from_utf8(p).unwrap(), std::str::from_utf8(s).unwrap());
                assert_eq!(glob_match(p, s), naive(p.as_bytes(), s.as_bytes()), "{p:?} vs {s:?}");
            }
        }
    }

    #[test]
    fn glob_matching_is_bounded_and_fails_closed() {
        // The exponential shape for a naive matcher: many stars,
        // a long run that almost matches, a final miss. This
        // returns at once; the old recursion would not finish.
        let pattern = format!("{}b", "*a".repeat(24));
        assert!(!glob_match(&pattern, &"a".repeat(200)));
        assert!(glob_match(&"*a".repeat(24), &"a".repeat(200)));
        let pattern = format!("{}b", "**/a".repeat(16));
        assert!(!glob_match(&pattern, &"a/".repeat(100)));
        // Over-limit inputs fail closed, even when they would
        // otherwise match; at-limit inputs still match.
        let over = "*".repeat(MAX_GLOB_PATTERN_BYTES + 1);
        assert!(!glob_match(&over, ""));
        assert!(!glob_match("**", &"a".repeat(MAX_GLOB_PATH_BYTES + 1)));
        let at_limit = format!("*{}", "a".repeat(MAX_GLOB_PATTERN_BYTES - 1));
        assert!(glob_match(&at_limit, &"a".repeat(MAX_GLOB_PATTERN_BYTES - 1)));
    }

    #[tokio::test]
    async fn glob_tools_refuse_over_limit_patterns_by_name() {
        let ctx = ToolContext::default();
        let over = "*".repeat(MAX_GLOB_PATTERN_BYTES + 1);
        let out = GlobTool.run(&ctx, &json!({"pattern": over})).await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("over the 1024-byte limit"), "{}", out.content);
        // Counts only: the pattern itself is never echoed back.
        assert!(!out.content.contains("***"), "{}", out.content);
        let out = GrepTool
            .run(&ctx, &json!({"pattern": "x", "glob": "*".repeat(MAX_GLOB_PATTERN_BYTES + 1)}))
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("over the 1024-byte limit"), "{}", out.content);
    }

    #[test]
    fn result_cap_marks_truncation() {
        let long = "x".repeat(100);
        let capped = cap_result(&long, 10);
        assert!(capped.contains("truncated from the middle"), "{capped}");
        assert!(capped.contains("90 of 100 characters omitted"), "{capped}");
        assert!(capped.contains("not saved anywhere"), "{capped}");
    }

    #[test]
    fn result_cap_keeps_head_and_tail() {
        // The end of a long output — the error, the summary —
        // survives; only the middle goes.
        let content = format!("HEAD{}TAIL", "m".repeat(100));
        let capped = cap_result(&content, 20);
        assert!(capped.starts_with("HEADmmmmmm"), "{capped}");
        assert!(capped.ends_with("mmmmmmTAIL"), "{capped}");
        assert!(
            capped.contains("88 of 108 characters omitted (kept the first 10 and last 10)"),
            "{capped}"
        );
        assert!(!capped.contains(&"m".repeat(50)), "{capped}");
    }

    #[test]
    fn result_cap_leaves_under_budget_content_unchanged() {
        assert_eq!(cap_result("short", 10), "short");
        assert_eq!(cap_result("exactly10!", 10), "exactly10!");
        assert_eq!(cap_result("", 0), "");
    }

    #[test]
    fn result_cap_cuts_on_character_boundaries() {
        // Multi-byte characters at both cut points must not
        // panic or split.
        let content = "é".repeat(50);
        let capped = cap_result(&content, 11);
        assert!(capped.starts_with(&"é".repeat(5)), "{capped}");
        assert!(capped.ends_with(&"é".repeat(6)), "{capped}");
        assert!(capped.contains("39 of 50 characters omitted"), "{capped}");
    }

    #[test]
    fn middle_truncation_composes_with_secret_redaction() {
        // The loop caps first (registry) and redacts second (the
        // convergence point in agent.rs): a secret kept in the
        // head or tail must still be redacted, and the marker
        // must survive redaction untouched.
        let content = format!(
            "API_KEY=supersecretvalue1\n{}\nAPI_KEY=supersecretvalue2",
            "m".repeat(200)
        );
        let capped = cap_result(&content, 80);
        let redacted = crate::memory::redact_secrets(&capped);
        assert!(!redacted.contains("supersecretvalue"), "{redacted}");
        assert!(redacted.contains("API_KEY=[redacted-secret]"), "{redacted}");
        assert!(redacted.contains("truncated from the middle"), "{redacted}");
    }

    #[test]
    fn bounded_scan_caps_a_long_line_with_no_newline() {
        // The standing hostile case: one line, no newline, far
        // past both budgets. Memory kept is the prefix cap, the
        // scan stops at its byte budget, and the partial line is
        // reported incomplete with a lower-bound size — never as
        // a whole line or as end of file.
        let data = vec![b'x'; 1_000_000];
        let mut lines = Vec::new();
        let scan = scan_bounded_lines(std::io::Cursor::new(data), 100_000, 4096, |line| {
            lines.push(line.clone());
            true
        })
        .unwrap();
        assert!(scan.scan_capped && !scan.reached_eof, "{scan:?}");
        assert_eq!(scan.bytes_scanned, 100_000);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text.len(), 4096);
        assert_eq!(lines[0].total_bytes, 100_000);
        assert!(lines[0].truncated && !lines[0].complete, "{:?}", lines[0]);
    }

    #[test]
    fn bounded_scan_counts_a_long_line_that_ends_in_budget() {
        let mut data = vec![b'y'; 10_000];
        data.extend_from_slice(b"\ntail\n");
        let mut lines = Vec::new();
        let scan = scan_bounded_lines(std::io::Cursor::new(data), MAX_FILE_SCAN_BYTES, 4096, |line| {
            lines.push(line.clone());
            true
        })
        .unwrap();
        assert!(scan.reached_eof && !scan.scan_capped, "{scan:?}");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].total_bytes, 10_000);
        assert!(lines[0].truncated && lines[0].complete);
        assert_eq!(lines[1].text, "tail");
        assert_eq!(lines[1].number, 2);
    }

    #[test]
    fn bounded_scan_preserves_normal_lines() {
        // CRLF endings, a final line with no newline, and the
        // empty / newline-terminated shapes keep `str::lines`
        // semantics exactly.
        let collect = |data: &[u8]| {
            let mut lines = Vec::new();
            let scan = scan_bounded_lines(std::io::Cursor::new(data.to_vec()), 1_000_000, 4096, |line| {
                lines.push((line.number, line.text.clone(), line.truncated));
                true
            })
            .unwrap();
            assert!(scan.reached_eof && !scan.scan_capped, "{scan:?}");
            lines
        };
        assert_eq!(
            collect(b"a\r\nb\nlast"),
            vec![(1, "a".to_string(), false), (2, "b".to_string(), false), (3, "last".to_string(), false)]
        );
        assert_eq!(collect(b""), Vec::new());
        assert_eq!(collect(b"a\n"), vec![(1, "a".to_string(), false)]);
        assert_eq!(collect(b"\n"), vec![(1, "".to_string(), false)]);
    }

    #[tokio::test]
    async fn read_and_grep_bound_hostile_files_honestly() {
        let dir = std::env::temp_dir().join(format!("oah-bounded-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = ToolContext {
            cwd: dir.clone(),
            bash_timeout_secs: 10,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };
        let reg = ToolRegistry::new(Arc::new(AllowGate));
        // One 200k line with no newline: read returns the kept
        // prefix plus a marker naming the true size.
        std::fs::write(dir.join("long.txt"), "x".repeat(200_000)).unwrap();
        let r = reg.execute(&ctx, "read", &json!({"path": "long.txt"})).await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.len() < 6_000, "bounded output, got {}", r.content.len());
        assert!(
            r.content.contains("line truncated: kept the first 4096 of 200000 bytes"),
            "{}",
            &r.content[r.content.len().saturating_sub(200)..]
        );
        // A needle past the kept prefix: grep must not claim a
        // clean "no matches" over coverage it did not have.
        std::fs::write(
            dir.join("hidden.txt"),
            format!("{}\n", "z".repeat(5_000) + "needle"),
        )
        .unwrap();
        let g = reg
            .execute(&ctx, "grep", &json!({"pattern": "needle", "path": "hidden.txt"}))
            .await;
        assert!(g.content.contains("no matches"), "{}", g.content);
        assert!(g.content.contains("scan incomplete"), "{}", g.content);
        // A needle inside the prefix still matches, marked.
        std::fs::write(
            dir.join("found.txt"),
            format!("needle{}\n", "z".repeat(5_000)),
        )
        .unwrap();
        let g2 = reg
            .execute(&ctx, "grep", &json!({"pattern": "needle", "path": "found.txt"}))
            .await;
        assert!(g2.content.contains("1 match(es)"), "{}", g2.content);
        assert!(g2.content.contains("line truncated"), "{}", g2.content);
        // Binary content in the requested range is refused as
        // text, not lossily forwarded.
        std::fs::write(dir.join("bin.dat"), b"a\0b\n").unwrap();
        let b = reg.execute(&ctx, "read", &json!({"path": "bin.dat"})).await;
        assert!(b.is_error && b.content.contains("binary"), "{}", b.content);
        // Offset past the end of a small file keeps its old,
        // exact error.
        std::fs::write(dir.join("small.txt"), "one\ntwo\n").unwrap();
        let o = reg
            .execute(&ctx, "read", &json!({"path": "small.txt", "offset": 5}))
            .await;
        assert!(o.is_error && o.content.contains("beyond end of file (2 lines)"), "{}", o.content);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn noninteractive_defaults_yield_to_user_environment() {
        // Nothing set: the full non-interactive set.
        let defaults = noninteractive_env_defaults_with(|_| false);
        for pair in [
            ("TERM", "dumb"),
            ("NO_COLOR", "1"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_EDITOR", "false"),
            ("GIT_SEQUENCE_EDITOR", "false"),
            ("GIT_PAGER", "cat"),
            ("PAGER", "cat"),
        ] {
            assert!(defaults.contains(&pair), "missing {pair:?} in {defaults:?}");
        }
        // Prompt/editor/pager values the user set deliberately
        // are not overridden; TERM/NO_COLOR describe the pipe
        // and are set regardless.
        let defaults = noninteractive_env_defaults_with(|_| true);
        assert_eq!(defaults, vec![("TERM", "dumb"), ("NO_COLOR", "1")]);
    }

    #[tokio::test]
    async fn bash_runs_noninteractive_and_env_overrides_win() {
        let ctx = ToolContext::default();
        let out = BashTool
            .run(
                &ctx,
                &json!({"command": "printf 'TERM=%s NO_COLOR=%s\\n' \"$TERM\" \"$NO_COLOR\""}),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("TERM=dumb NO_COLOR=1"), "{}", out.content);

        // Per-call env wins over the defaults, and null removes.
        let out = BashTool
            .run(
                &ctx,
                &json!({
                    "command": "printf 'TERM=%s NO_COLOR=%s CUSTOM=%s\\n' \"$TERM\" \"${NO_COLOR-unset}\" \"$CUSTOM\"",
                    "env": {"TERM": "xterm-256color", "NO_COLOR": null, "CUSTOM": "yes"}
                }),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("TERM=xterm-256color NO_COLOR=unset CUSTOM=yes"),
            "{}",
            out.content
        );

        // stdin is closed: a read sees EOF at once instead of
        // hanging for input nobody can type.
        let out = BashTool
            .run(&ctx, &json!({"command": "read line; echo \"read_exit=$?\""}))
            .await;
        assert!(out.content.contains("read_exit=1"), "{}", out.content);

        // A mistyped override is an error, never silently ignored.
        let out = BashTool
            .run(&ctx, &json!({"command": "true", "env": {"TERM": 42}}))
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("must be a string or null"), "{}", out.content);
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

    /// A gate that records every request it is consulted with
    /// and allows each one — the counting gate that proves
    /// approval is per attempt, never cached.
    struct CountingGate {
        requests: std::sync::Mutex<Vec<ApprovalRequest>>,
    }

    impl ApprovalGate for CountingGate {
        fn approve(&self, request: &ApprovalRequest) -> Approval {
            self.requests.lock().unwrap().push(request.clone());
            Approval::Allow
        }
    }

    #[tokio::test]
    async fn approval_is_one_attempt_with_exact_scope_and_never_cached() {
        // Two identical human-only calls must consult the gate
        // twice: approving the first attempt approves nothing
        // about the second. (`echo git push` matches the
        // human-only pattern but only prints, so the allowed
        // attempts are harmless.)
        let gate = Arc::new(CountingGate {
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let mut reg = ToolRegistry::new(gate.clone());
        reg.write_scope = Some(vec!["src/**".to_string()]);
        let dir = std::env::temp_dir().join(format!("oah-approve-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = ToolContext {
            cwd: dir.clone(),
            bash_timeout_secs: 10,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };
        for _ in 0..2 {
            let out = reg
                .execute(&ctx, "bash", &json!({"command": "echo git push"}))
                .await;
            assert!(!out.is_error, "{}", out.content);
        }
        let requests = gate.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "a retry must ask again, not reuse approval"
        );
        for request in requests.iter() {
            assert_eq!(request.tool, "bash");
            assert_eq!(request.subject, "bash: echo git push");
            assert_eq!(request.pattern, "git push");
            assert_eq!(request.cwd.as_deref(), Some(dir.as_path()));
            let sandbox = request.sandbox.as_deref().unwrap();
            assert!(sandbox.contains("off"), "{sandbox}");
            assert!(sandbox.contains("network unrestricted"), "{sandbox}");
            assert!(
                sandbox.contains("saved credential locations visible"),
                "{sandbox}"
            );
            assert_eq!(
                request.write_scope,
                ApprovalWriteScope::Declared(vec!["src/**".to_string()])
            );
            // What the human is shown carries the same scope,
            // and states the one-attempt limit.
            let shown = request.describe_scope();
            assert!(shown.contains("tool: bash"), "{shown}");
            assert!(shown.contains("action: bash: echo git push"), "{shown}");
            assert!(
                shown.contains("matched human-only pattern: git push"),
                "{shown}"
            );
            assert!(
                shown.contains(&format!("working directory: {}", dir.display())),
                "{shown}"
            );
            assert!(shown.contains("sandbox: off"), "{shown}");
            assert!(shown.contains("write scope: declared [src/**]"), "{shown}");
            assert!(shown.contains("this one attempt only"), "{shown}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A denial records *why*: a run with no approval channel,
    /// standing approval that does not cover the request, and a
    /// closed approval input are different facts in the blocked
    /// result — never one generic "no", and never an approval.
    #[tokio::test]
    async fn denial_records_its_reason() {
        let dir = std::env::temp_dir().join(format!("oah-deny-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = ToolContext {
            cwd: dir.clone(),
            bash_timeout_secs: 10,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };
        // No channel (non-interactive default): human-only call
        // denied, reason recorded, command not run.
        let reg = ToolRegistry::new(Arc::new(DenyGate));
        let out = reg
            .execute(&ctx, "bash", &json!({"command": "echo git push"}))
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains(
                "approval denied: no approval channel is available in this run (non-interactive)"
            ),
            "{}",
            out.content
        );
        // Standing approval only: an outside-workspace read is
        // denied as not covered, not as a human decline.
        let outside = dir.join("..").join("oah-deny-outside.txt");
        let reg = ToolRegistry::new(Arc::new(AllowGate));
        let out = reg
            .execute(
                &ctx,
                "read",
                &json!({"path": outside.to_string_lossy()}),
            )
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains(
                "Approval denied: standing approval (--approve-all) does not cover this request"
            ),
            "{}",
            out.content
        );
        // A gate whose channel closed mid-decision: the denial
        // says the input closed, so nobody reads it later as a
        // human refusing.
        struct ClosedGate;
        impl ApprovalGate for ClosedGate {
            fn approve(&self, _request: &ApprovalRequest) -> Approval {
                Approval::Deny(DenialReason::InputClosed)
            }
        }
        let reg = ToolRegistry::new(Arc::new(ClosedGate));
        let out = reg
            .execute(&ctx, "bash", &json!({"command": "echo git push"}))
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains(
                "approval denied: approval input closed (EOF) before a decision was given"
            ),
            "{}",
            out.content
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn approval_scope_marks_unknowns_plainly() {
        // A call site that cannot establish the cwd, sandbox, or
        // write scope says so — unknowns are never dressed up as
        // known bounds, and undeclared is not unknown.
        let request = ApprovalRequest {
            tool: "team".to_string(),
            subject: "team: spawn".to_string(),
            pattern: "team: spawn".to_string(),
            cwd: None,
            sandbox: None,
            write_scope: ApprovalWriteScope::Unknown,
            standing_approval_allowed: true,
        };
        let shown = request.describe_scope();
        assert!(shown.contains("working directory: unknown"), "{shown}");
        assert!(shown.contains("sandbox: unknown"), "{shown}");
        assert!(shown.contains("write scope: unknown"), "{shown}");
        let undeclared = ApprovalRequest {
            write_scope: ApprovalWriteScope::Undeclared,
            ..request
        };
        let shown = undeclared.describe_scope();
        assert!(shown.contains("write scope: none declared"), "{shown}");
    }

    /// A workspace with one file inside it and one outside it,
    /// for the outside-workspace read boundary tests.
    fn read_boundary_fixture() -> (PathBuf, PathBuf, ToolContext) {
        let root =
            std::env::temp_dir().join(format!("oah-read-boundary-{}", uuid::Uuid::new_v4()));
        let ws = root.join("ws");
        let outside = root.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws.join("inside.txt"), "inside needle\n").unwrap();
        std::fs::write(outside.join("secret.txt"), "outside needle\n").unwrap();
        let ctx = ToolContext {
            cwd: ws.clone(),
            bash_timeout_secs: 10,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };
        (root, outside, ctx)
    }

    #[tokio::test]
    async fn outside_workspace_read_asks_fresh_and_approve_all_does_not_cover() {
        let (root, outside, ctx) = read_boundary_fixture();
        let secret = outside.join("secret.txt");
        let secret_arg = secret.to_string_lossy().to_string();

        // Inside the workspace: unchanged — even the deny gate
        // is never consulted for an ordinary read.
        let deny = ToolRegistry::new(Arc::new(DenyGate));
        let inside = deny
            .execute(&ctx, "read", &json!({"path": "inside.txt"}))
            .await;
        assert!(!inside.is_error, "{}", inside.content);
        assert!(inside.content.contains("inside needle"), "{}", inside.content);
        let inside_grep = deny
            .execute(&ctx, "grep", &json!({"pattern": "needle"}))
            .await;
        assert!(!inside_grep.is_error, "{}", inside_grep.content);
        assert!(
            inside_grep.content.contains("inside.txt"),
            "{}",
            inside_grep.content
        );

        // Outside, non-interactive default: denied, and the
        // content does not leak into the denial.
        let blocked = deny
            .execute(&ctx, "read", &json!({"path": secret_arg}))
            .await;
        assert!(blocked.is_error, "{}", blocked.content);
        assert!(
            blocked.content.contains("outside-workspace read blocked"),
            "{}",
            blocked.content
        );
        assert!(!blocked.content.contains("outside needle"), "{}", blocked.content);

        // Standing approval (--approve-all) does not silently
        // cover it either — absolute path, `..` traversal, and
        // grep alike.
        let allow = ToolRegistry::new(Arc::new(AllowGate));
        for (name, input) in [
            ("read", json!({"path": secret_arg})),
            ("read", json!({"path": "../outside/secret.txt"})),
            (
                "grep",
                json!({"pattern": "needle", "path": outside.to_string_lossy()}),
            ),
        ] {
            let out = allow.execute(&ctx, name, &input).await;
            assert!(out.is_error, "{name} {input}: {}", out.content);
            assert!(
                out.content.contains("outside-workspace read blocked"),
                "{name} {input}: {}",
                out.content
            );
            assert!(
                out.content.contains("--approve-all) does not cover it"),
                "{name} {input}: {}",
                out.content
            );
            assert!(!out.content.contains("outside needle"), "{}", out.content);
        }

        // A gate that decides fresh (the interactive prompt)
        // can approve exactly this attempt — and a retry asks
        // again; nothing is cached.
        let gate = Arc::new(CountingGate {
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let asking = ToolRegistry::new(gate.clone());
        for _ in 0..2 {
            let out = asking
                .execute(&ctx, "read", &json!({"path": secret_arg}))
                .await;
            assert!(!out.is_error, "{}", out.content);
            assert!(out.content.contains("outside needle"), "{}", out.content);
        }
        let requests = gate.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "a retry must ask again");
        for request in requests.iter() {
            assert_eq!(request.tool, "read");
            assert!(
                request.subject.contains(&secret.display().to_string()),
                "{}",
                request.subject
            );
            assert!(!request.standing_approval_allowed, "{request:?}");
            let shown = request.describe_scope();
            assert!(
                shown.contains("standing approval (--approve-all) does not cover this"),
                "{shown}"
            );
            assert!(shown.contains("this one attempt only"), "{shown}");
        }
        drop(requests);

        // Approved fresh, grep outside works too.
        let grep_out = asking
            .execute(
                &ctx,
                "grep",
                &json!({"pattern": "needle", "path": outside.to_string_lossy()}),
            )
            .await;
        assert!(!grep_out.is_error, "{}", grep_out.content);
        assert!(
            grep_out.content.contains("outside needle"),
            "{}",
            grep_out.content
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn standing_gate_delegates_only_fresh_approval_requests() {
        // --approve-all with a human present: human-only
        // actions run unasked, outside reads still ask.
        let (root, outside, ctx) = read_boundary_fixture();
        let fresh = Arc::new(CountingGate {
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let reg = ToolRegistry::new(Arc::new(StandingGate::new(fresh.clone())));
        let human_only = reg
            .execute(&ctx, "bash", &json!({"command": "echo git push"}))
            .await;
        assert!(!human_only.is_error, "{}", human_only.content);
        assert_eq!(
            fresh.requests.lock().unwrap().len(),
            0,
            "standing approval must not ask about human-only actions"
        );
        let secret = outside.join("secret.txt");
        let read = reg
            .execute(
                &ctx,
                "read",
                &json!({"path": secret.to_string_lossy()}),
            )
            .await;
        assert!(!read.is_error, "{}", read.content);
        assert_eq!(
            fresh.requests.lock().unwrap().len(),
            1,
            "an outside read must reach the fresh gate"
        );

        // --approve-all with nobody to ask: the fresh gate
        // denies, so the outside read is blocked while the
        // human-only action still runs.
        let reg = ToolRegistry::new(Arc::new(StandingGate::new(Arc::new(DenyGate))));
        let read = reg
            .execute(
                &ctx,
                "read",
                &json!({"path": secret.to_string_lossy()}),
            )
            .await;
        assert!(read.is_error, "{}", read.content);
        assert!(
            read.content.contains("outside-workspace read blocked"),
            "{}",
            read.content
        );
        let human_only = reg
            .execute(&ctx, "bash", &json!({"command": "echo git push"}))
            .await;
        assert!(!human_only.is_error, "{}", human_only.content);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn nonliteral_deletion_targets_are_detected() {
        // Targets decided at run time — by the filesystem, the
        // environment, another command, or a shifted working
        // directory — are not literally visible and must ask
        // fresh, however the deletion is spelled.
        let flagged = [
            "rm -rf *",
            "rm *.log",
            "rm -rf build/*",
            "rm -rf ?.txt",
            "rm -rf [ab].txt",
            "rm -rf $DIR",
            "rm -rf ${DIR}/build",
            "rm -rf \"$DIR/build\"",
            "rm -rf $(cat list.txt)",
            "rm -rf `cat list.txt`",
            "rm -rf ~",
            "rm -rf ~/",
            "cd build && rm -rf *",
            "cd build && rm -rf out",
            "(cd build; rm -rf out)",
            "sudo rm -rf *",
            "env FOO=1 rm -rf $X",
            "timeout 5 rm -rf *",
            "rm -$FLAGS build",
            "rm -rf -- *",
            "for f in *.log; do rm \"$f\"; done",
            "ls *.log | xargs rm -rf",
            "xargs -0 rm < list.txt",
            "find . -name '*.tmp' -delete",
            "find build -delete",
            "find . -exec rm -rf {} +",
            "bash -c 'rm -rf *'",
            "sh -lc \"rm -rf $DIR\"",
            "eval rm -rf '*'", // joined, the glob is live again
            "echo $(rm -rf *)",
            "git clean -fdx",
            "git clean -fd -- *.log",
            "git rm -rf *",
            "unlink $FILE",
            "shred -u *.key",
        ];
        for command in flagged {
            assert!(
                nonliteral_deletion_reason("bash", &json!({"command": command})).is_some(),
                "should ask fresh: {command}"
            );
        }

        // Literal targets keep existing behaviour, and merely
        // mentioning a deletion is not deleting.
        let clean = [
            "rm -rf build",
            "rm file.txt",
            "rm -rf /tmp/build",
            "rm -rf './build dir'",
            "rm -rf '*'",
            "rm -rf '$DIR'",
            "rm -rf \\*",
            "rm -rf ~/cache/build",
            "rm -rf file.{txt,md}",
            "echo rm -rf *",
            "echo \"rm -rf *\"",
            "# rm -rf *\nls",
            "ls *",
            "grep -r pattern *",
            "cd build && rm -rf /tmp/out",
            "cd build && ls *",
            "(cd build; ls); rm -rf out",
            "git clean -n",
            "git clean -fd build",
            "git rm --cached file.txt",
            "find . -name '*.tmp' -print",
            "find . -exec echo {} +",
            "xargs echo",
            "cat <<EOF\nrm -rf *\nEOF",
            "rm -rf build 2>/dev/null",
            "command -v rm",
        ];
        for command in clean {
            assert_eq!(
                nonliteral_deletion_reason("bash", &json!({"command": command})),
                None,
                "should keep existing behaviour: {command}"
            );
        }

        // argv runs without a shell: its words are literal, so
        // a `*` there names a file called `*`. A nested shell
        // or stdin-fed targets are judged as in a command.
        assert_eq!(
            nonliteral_deletion_reason(
                "bash",
                &json!({"argv": ["rm", "-rf", "*"]})
            ),
            None
        );
        assert!(
            nonliteral_deletion_reason(
                "bash",
                &json!({"argv": ["bash", "-c", "rm -rf *"]})
            )
            .is_some()
        );
        assert!(
            nonliteral_deletion_reason("bash", &json!({"argv": ["xargs", "rm"]}))
                .is_some()
        );
        // Other tools keep their existing bounds.
        assert_eq!(
            nonliteral_deletion_reason("read", &json!({"path": "*"})),
            None
        );
    }

    #[tokio::test]
    async fn nonliteral_deletion_asks_fresh_and_approve_all_does_not_cover() {
        let root =
            std::env::temp_dir().join(format!("oah-delete-boundary-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(root.join("literaldir")).unwrap();
        std::fs::write(root.join("a.log"), "a").unwrap();
        std::fs::write(root.join("b.log"), "b").unwrap();
        std::fs::write(root.join("sub/inner.txt"), "inner").unwrap();
        std::fs::write(root.join("literaldir/file.txt"), "x").unwrap();
        let ctx = ToolContext {
            cwd: root.clone(),
            bash_timeout_secs: 10,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };

        // Standing approval (--approve-all) does not silently
        // cover a glob, a variable, or a relative target after
        // a directory change — and nothing is deleted.
        let allow = ToolRegistry::new(Arc::new(AllowGate));
        for command in [
            "rm -rf *.log",
            "rm *.log",
            "rm -rf \"$DIR\"",
            "cd sub && rm -rf inner.txt",
        ] {
            let out = allow
                .execute(&ctx, "bash", &json!({"command": command}))
                .await;
            assert!(out.is_error, "{command}: {}", out.content);
            assert!(
                out.content.contains("non-literal deletion blocked"),
                "{command}: {}",
                out.content
            );
            assert!(
                out.content.contains("--approve-all) does not cover it"),
                "{command}: {}",
                out.content
            );
        }
        assert!(root.join("a.log").exists());
        assert!(root.join("b.log").exists());
        assert!(root.join("sub/inner.txt").exists());

        // A literal-target delete keeps existing behaviour:
        // standing approval covers `rm -rf <literal>` unasked.
        let out = allow
            .execute(&ctx, "bash", &json!({"command": "rm -rf literaldir"}))
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(!root.join("literaldir").exists());

        // Non-interactive default: denied, files untouched.
        let deny = ToolRegistry::new(Arc::new(DenyGate));
        let out = deny
            .execute(&ctx, "bash", &json!({"command": "rm *.log"}))
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("non-interactive runs deny by default"),
            "{}",
            out.content
        );
        assert!(root.join("a.log").exists());

        // --approve-all with a human present: the literal
        // human-only delete runs unasked, the glob delete asks
        // the fresh gate — once per attempt, never cached.
        let fresh = Arc::new(CountingGate {
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let reg = ToolRegistry::new(Arc::new(StandingGate::new(fresh.clone())));
        std::fs::create_dir_all(root.join("literal2")).unwrap();
        let out = reg
            .execute(&ctx, "bash", &json!({"command": "rm -rf literal2"}))
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            fresh.requests.lock().unwrap().len(),
            0,
            "standing approval must not ask about literal human-only actions"
        );
        for _ in 0..2 {
            std::fs::write(root.join("a.log"), "a").unwrap();
            let out = reg
                .execute(&ctx, "bash", &json!({"command": "rm *.log"}))
                .await;
            assert!(!out.is_error, "{}", out.content);
            assert!(!root.join("a.log").exists());
        }
        let requests = fresh.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "a retry must ask again");
        for request in requests.iter() {
            assert_eq!(request.tool, "bash");
            assert!(
                request.pattern.contains("not literally visible"),
                "{}",
                request.pattern
            );
            assert!(!request.standing_approval_allowed, "{request:?}");
            let shown = request.describe_scope();
            assert!(
                shown.contains("standing approval (--approve-all) does not cover this"),
                "{shown}"
            );
            assert!(shown.contains("this one attempt only"), "{shown}");
        }
        drop(requests);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn instruction_file_shell_writes_are_detected_reads_are_not() {
        let ctx = ToolContext::default();
        // Commands that clearly write to an instruction file,
        // however the write is spelled.
        let flagged = [
            "echo rule > CLAUDE.md",
            "echo rule >> pkg/AGENTS.md",
            "echo rule > .claude/CLAUDE.md",
            "cat notes.txt > GEMINI.md",
            "echo rule > .cursorrules",
            "echo rule 2> CLAUDE.md",
            "echo rule > $HOME/CLAUDE.md",
            "echo x | tee CLAUDE.md",
            "echo x | tee -a docs/AGENTS.md notes.txt",
            "sed -i 's/old/new/' CLAUDE.md",
            "sed -i.bak -e 's/old/new/' AGENTS.md",
            "sed --in-place 's/old/new/' GEMINI.md",
            "sed -ni 's/old/new/p' CLAUDE.md",
            "cp notes.txt CLAUDE.md",
            "mv draft.md sub/AGENTS.md",
            "cp CLAUDE.md pkg/",
            "cp notes.txt AGENTS.md -t pkg",
            "sudo cp notes.txt CLAUDE.md",
            "bash -c 'echo rule > CLAUDE.md'",
            "echo $(tee CLAUDE.md)",
            "eval 'echo rule > CLAUDE.md'",
            "cat > CLAUDE.md <<EOF\nrule\nEOF",
        ];
        for command in flagged {
            assert!(
                instruction_file_write_target(&ctx, "bash", &json!({"command": command}))
                    .is_some(),
                "should ask fresh: {command}"
            );
        }

        // Reading an instruction file, copying away from it, or
        // merely mentioning its name is not a rule change.
        let clean = [
            "cat CLAUDE.md",
            "grep -n rule CLAUDE.md AGENTS.md",
            "head -20 CLAUDE.md > notes.txt",
            "echo \"rule > CLAUDE.md\"",
            "echo 'tee CLAUDE.md'",
            "sed 's/old/new/' CLAUDE.md",
            "sed -n p CLAUDE.md > out.txt",
            "cp CLAUDE.md backup.md",
            "diff CLAUDE.md AGENTS.md",
            "echo x | tee notes.txt",
            "cp notes.txt other.md",
            "ls CLAUDE.md",
            "grep CLAUDE.md notes.txt",
            "echo CLAUDE.md > notes.txt",
            "cat <<EOF\n> CLAUDE.md\nEOF",
            "# echo rule > CLAUDE.md\nls",
        ];
        for command in clean {
            assert_eq!(
                instruction_file_write_target(&ctx, "bash", &json!({"command": command})),
                None,
                "should keep existing behaviour: {command}"
            );
        }

        // argv runs without a shell; its words are one simple
        // command, so a `cp`/`tee` destination still counts
        // and a `cat` still only reads.
        assert!(instruction_file_write_target(
            &ctx,
            "bash",
            &json!({"argv": ["cp", "notes.txt", "CLAUDE.md"]})
        )
        .is_some());
        assert!(instruction_file_write_target(
            &ctx,
            "bash",
            &json!({"argv": ["tee", "AGENTS.md"]})
        )
        .is_some());
        assert_eq!(
            instruction_file_write_target(&ctx, "bash", &json!({"argv": ["cat", "CLAUDE.md"]})),
            None
        );
        // The read/grep tools never write, whatever they name.
        assert_eq!(
            instruction_file_write_target(&ctx, "read", &json!({"path": "CLAUDE.md"})),
            None
        );
    }

    #[tokio::test]
    async fn instruction_file_write_asks_fresh_and_approve_all_does_not_cover() {
        let root = std::env::temp_dir()
            .join(format!("oah-instruction-boundary-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("CLAUDE.md"), "# Rules\n\n- Be careful.\n").unwrap();
        std::fs::write(root.join("AGENTS.md"), "# Agents\n").unwrap();
        std::fs::write(root.join("notes.txt"), "notes\n").unwrap();
        let ctx = ToolContext {
            cwd: root.clone(),
            bash_timeout_secs: 10,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };

        // Standing approval (--approve-all) does not silently
        // cover a write, an edit, a nested instruction file,
        // or a shell redirection onto one — and nothing
        // changes on disk.
        let allow = ToolRegistry::new(Arc::new(AllowGate));
        for (tool, input) in [
            (
                "write",
                json!({"path": "CLAUDE.md", "content": "# New rules\n"}),
            ),
            (
                "edit",
                json!({"path": "AGENTS.md", "old_text": "# Agents", "new_text": "# Changed"}),
            ),
            (
                "write",
                json!({"path": "pkg/GEMINI.md", "content": "# Nested\n"}),
            ),
            (
                "write",
                json!({"path": ".claude/CLAUDE.md", "content": "# Nested\n"}),
            ),
            (
                "bash",
                json!({"command": "echo '- new rule' >> CLAUDE.md"}),
            ),
        ] {
            let out = allow.execute(&ctx, tool, &input).await;
            assert!(out.is_error, "{tool} {input}: {}", out.content);
            assert!(
                out.content.contains("instruction file write blocked"),
                "{tool} {input}: {}",
                out.content
            );
            assert!(
                out.content
                    .contains("changes the rules future agents in this tree work under"),
                "{tool} {input}: {}",
                out.content
            );
            assert!(
                out.content.contains("--approve-all) does not cover it"),
                "{tool} {input}: {}",
                out.content
            );
            assert!(
                out.content.contains(
                    "Approval denied: standing approval (--approve-all) does not cover this request"
                ),
                "{tool} {input}: {}",
                out.content
            );
        }
        assert_eq!(
            std::fs::read_to_string(root.join("CLAUDE.md")).unwrap(),
            "# Rules\n\n- Be careful.\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("AGENTS.md")).unwrap(),
            "# Agents\n"
        );
        assert!(!root.join("pkg/GEMINI.md").exists());
        assert!(!root.join(".claude/CLAUDE.md").exists());

        // Non-interactive default: denied, reason recorded,
        // file untouched.
        let deny = ToolRegistry::new(Arc::new(DenyGate));
        let out = deny
            .execute(
                &ctx,
                "write",
                &json!({"path": "CLAUDE.md", "content": "# New rules\n"}),
            )
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("non-interactive runs deny by default"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains(
                "Approval denied: no approval channel is available in this run (non-interactive)"
            ),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(root.join("CLAUDE.md")).unwrap(),
            "# Rules\n\n- Be careful.\n"
        );

        // Ordinary writes and reads of the instruction file
        // itself are unchanged: a normal file writes under
        // standing approval, and reading CLAUDE.md never
        // reaches the gate at all.
        let out = allow
            .execute(
                &ctx,
                "write",
                &json!({"path": "notes.txt", "content": "updated\n"}),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(root.join("notes.txt")).unwrap(),
            "updated\n"
        );
        let out = deny
            .execute(&ctx, "read", &json!({"path": "CLAUDE.md"}))
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("Be careful."), "{}", out.content);
        let out = deny
            .execute(&ctx, "bash", &json!({"command": "cat CLAUDE.md"}))
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("Be careful."), "{}", out.content);
        let out = deny
            .execute(
                &ctx,
                "grep",
                &json!({"pattern": "careful", "path": "CLAUDE.md"}),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("careful"), "{}", out.content);

        // --approve-all with a human present: the ordinary
        // write runs unasked, the instruction-file write asks
        // the fresh gate — once per attempt, never cached —
        // and an explicit fresh approval lets it through.
        let fresh = Arc::new(CountingGate {
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let reg = ToolRegistry::new(Arc::new(StandingGate::new(fresh.clone())));
        let out = reg
            .execute(
                &ctx,
                "write",
                &json!({"path": "notes.txt", "content": "again\n"}),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            fresh.requests.lock().unwrap().len(),
            0,
            "standing approval must not ask about ordinary writes"
        );
        for content in ["# Rules v2\n", "# Rules v3\n"] {
            let out = reg
                .execute(
                    &ctx,
                    "write",
                    &json!({"path": "CLAUDE.md", "content": content}),
                )
                .await;
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(
                std::fs::read_to_string(root.join("CLAUDE.md")).unwrap(),
                content
            );
        }
        let requests = fresh.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "a retry must ask again");
        for request in requests.iter() {
            assert_eq!(request.tool, "write");
            assert!(
                request.pattern.contains("agent instruction file write"),
                "{}",
                request.pattern
            );
            assert!(request.pattern.contains("CLAUDE.md"), "{}", request.pattern);
            assert!(!request.standing_approval_allowed, "{request:?}");
            let shown = request.describe_scope();
            assert!(
                shown.contains("standing approval (--approve-all) does not cover this"),
                "{shown}"
            );
            assert!(shown.contains("this one attempt only"), "{shown}");
        }
        drop(requests);
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_write_to_an_instruction_file_asks_fresh() {
        // A symlink with an ordinary name pointing at an
        // instruction file: the write lands on the rules, so
        // standing approval does not cover it.
        let root = std::env::temp_dir()
            .join(format!("oah-instruction-symlink-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("CLAUDE.md"), "# Rules\n").unwrap();
        std::os::unix::fs::symlink(root.join("CLAUDE.md"), root.join("link.md")).unwrap();
        let ctx = ToolContext {
            cwd: root.clone(),
            bash_timeout_secs: 10,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };
        let allow = ToolRegistry::new(Arc::new(AllowGate));
        let out = allow
            .execute(
                &ctx,
                "write",
                &json!({"path": "link.md", "content": "# New rules\n"}),
            )
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("instruction file write blocked"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(root.join("CLAUDE.md")).unwrap(),
            "# Rules\n"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_read_out_of_the_workspace_asks_fresh() {
        // A symlink inside the workspace pointing out of it is
        // an outside read: the file the read would actually
        // open is what counts, not the spelling of the path.
        let (root, outside, ctx) = read_boundary_fixture();
        std::os::unix::fs::symlink(
            outside.join("secret.txt"),
            ctx.cwd.join("link.txt"),
        )
        .unwrap();
        let allow = ToolRegistry::new(Arc::new(AllowGate));
        let out = allow
            .execute(&ctx, "read", &json!({"path": "link.txt"}))
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("outside-workspace read blocked"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("outside needle"), "{}", out.content);
        std::fs::remove_dir_all(&root).ok();
    }

    /// A tool whose gate subject is empty: matched by name, but
    /// there is nothing exact for a human to approve.
    struct EmptySubjectTool;

    #[async_trait]
    impl Tool for EmptySubjectTool {
        fn def(&self) -> ToolDef {
            ToolDef {
                name: "emptytool".to_string(),
                description: "test tool with an empty gate subject".to_string(),
                input_schema: json!({"type": "object"}),
            }
        }
        fn gate_subject(&self, _input: &Value) -> String {
            String::new()
        }
        async fn run(&self, _ctx: &ToolContext, _input: &Value) -> ToolOutput {
            ToolOutput::ok("ran")
        }
    }

    #[tokio::test]
    async fn empty_subject_denies_without_consulting_the_gate() {
        // Even a gate that would allow everything (the
        // --approve-all standing approval) is not consulted:
        // an unidentifiable action has no scope to approve.
        let gate = Arc::new(CountingGate {
            requests: std::sync::Mutex::new(Vec::new()),
        });
        let mut reg = ToolRegistry::new(gate.clone());
        reg.human_only = vec!["emptytool".to_string()];
        reg.register_external(Box::new(EmptySubjectTool));
        let out = reg
            .execute(&ToolContext::default(), "emptytool", &json!({}))
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("scope cannot be established"),
            "{}",
            out.content
        );
        assert!(out.content.contains("empty subject"), "{}", out.content);
        assert_eq!(gate.requests.lock().unwrap().len(), 0);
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
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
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
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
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

    fn scoped_registry(scope: Vec<String>) -> ToolRegistry {
        let mut reg = ToolRegistry::new(Arc::new(AllowGate));
        reg.write_scope = Some(scope);
        reg
    }

    #[tokio::test]
    async fn write_scope_allows_in_scope_and_refuses_out_of_scope() {
        let dir = std::env::temp_dir().join(format!("oah-scope-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let ctx = ToolContext {
            cwd: dir.clone(),
            bash_timeout_secs: 10,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };
        let reg = scoped_registry(vec!["src/**".to_string()]);
        let ok = reg
            .execute(&ctx, "write", &json!({"path": "src/lib.rs", "content": "x"}))
            .await;
        assert!(!ok.is_error, "{}", ok.content);
        // Out of scope: refused, and the file must not exist.
        let no = reg
            .execute(&ctx, "write", &json!({"path": "docs/evil.md", "content": "x"}))
            .await;
        assert!(no.is_error && no.content.contains("out-of-scope"), "{}", no.content);
        assert!(!dir.join("docs/evil.md").exists());
        // Edit is enforced too.
        let no_edit = reg
            .execute(
                &ctx,
                "edit",
                &json!({"path": "docs/evil.md", "old_text": "a", "new_text": "b"}),
            )
            .await;
        assert!(no_edit.is_error && no_edit.content.contains("out-of-scope"));
        // Reads are not scope-limited.
        let read = reg.execute(&ctx, "read", &json!({"path": "src/lib.rs"})).await;
        assert!(!read.is_error, "{}", read.content);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn write_scope_resists_dotdot_traversal() {
        // Adversarial: `src/../../escape` normalizes outside the
        // scope (and outside the workspace) — it must be refused,
        // not pattern-matched against the raw string.
        let dir = std::env::temp_dir().join(format!("oah-scope-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let ctx = ToolContext {
            cwd: dir.clone(),
            bash_timeout_secs: 10,
            checkpoints: None,
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };
        let reg = scoped_registry(vec!["src/**".to_string()]);
        let out = reg
            .execute(
                &ctx,
                "write",
                &json!({"path": "src/../../escape.txt", "content": "x"}),
            )
            .await;
        assert!(out.is_error && out.content.contains("out-of-scope"), "{}", out.content);
        // An absolute path outside the workspace is refused too.
        let abs_target = std::env::temp_dir().join("oah-scope-absolute-escape.txt");
        let out2 = reg
            .execute(
                &ctx,
                "write",
                &json!({"path": abs_target.to_string_lossy(), "content": "x"}),
            )
            .await;
        assert!(out2.is_error && out2.content.contains("out-of-scope"), "{}", out2.content);
        assert!(!abs_target.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn registry_snapshots_into_the_open_checkpoint() {
        // End to end: the registry snapshots before a write, so a
        // rewind restores the pre-run bytes.
        let dir = std::env::temp_dir().join(format!("oah-cp-reg-{}", uuid::Uuid::new_v4()));
        let root = dir.join("work");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "original").unwrap();
        let store = Arc::new(std::sync::Mutex::new(
            crate::checkpoints::CheckpointStore::open_at(dir.join("store")).unwrap(),
        ));
        let id = {
            let mut s = store.lock().unwrap();
            s.begin("task", &root, 0).unwrap()
        };
        let ctx = ToolContext {
            cwd: root.clone(),
            bash_timeout_secs: 10,
            checkpoints: Some(store.clone()),
            sandbox: crate::sandbox::SandboxPolicy::off(),
        };
        let reg = ToolRegistry::new(Arc::new(AllowGate));
        let w = reg
            .execute(&ctx, "write", &json!({"path": "a.txt", "content": "changed"}))
            .await;
        assert!(!w.is_error, "{}", w.content);
        let w2 = reg
            .execute(&ctx, "write", &json!({"path": "b.txt", "content": "created"}))
            .await;
        assert!(!w2.is_error, "{}", w2.content);
        let report = store.lock().unwrap().restore(&id).unwrap();
        assert_eq!(report.restored.len(), 1);
        assert_eq!(report.deleted.len(), 1);
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "original");
        assert!(!root.join("b.txt").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn sandboxed_bash_cannot_write_outside_the_workspace() {
        // Real-backend smoke test (bubblewrap on Linux): a write
        // inside the workspace succeeds; a write to $HOME — outside
        // the workspace and /tmp — must fail and leave nothing.
        let policy = crate::sandbox::SandboxPolicy::workspace(
            false,
            Vec::new(),
            crate::sandbox::CredentialVisibility::Hidden,
        );
        if policy.backend_name().is_none() {
            return; // no backend on this machine: fail-closed is unit-tested
        }
        let dir = std::env::temp_dir().join(format!("oah-sbx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        let escape = home.join(format!("oah-sandbox-escape-{}", uuid::Uuid::new_v4()));
        let mut ctx = ToolContext {
            cwd: dir.clone(),
            bash_timeout_secs: 30,
            checkpoints: None,
            sandbox: policy,
        };
        let reg = ToolRegistry::new(Arc::new(AllowGate));
        let mut inside = reg
            .execute(
                &ctx,
                "bash",
                &json!({"argv": ["touch", "inside.txt"]}),
            )
            .await;
        if inside.is_error && inside.content.contains("RTM_NEWADDR") {
            // This environment (a restricted container) cannot
            // create a network namespace at all — bwrap fails
            // before the command runs, i.e. fail-closed, which is
            // safe but untestable here. Retry with network allowed
            // so the write-isolation assertions still run; the
            // network-off argv is unit-tested in sandbox.rs.
            ctx.sandbox = crate::sandbox::SandboxPolicy::workspace(
                true,
                Vec::new(),
                crate::sandbox::CredentialVisibility::Hidden,
            );
            inside = reg
                .execute(
                    &ctx,
                    "bash",
                    &json!({"argv": ["touch", "inside.txt"]}),
                )
                .await;
        }
        assert!(!inside.is_error, "sandboxed in-workspace write failed: {}", inside.content);
        assert!(dir.join("inside.txt").exists());
        let outside = reg
            .execute(
                &ctx,
                "bash",
                &json!({"argv": ["touch", escape.to_string_lossy()] }),
            )
            .await;
        assert!(outside.is_error, "sandboxed escape write unexpectedly succeeded");
        assert!(!escape.exists(), "the sandbox let a write escape the workspace");
        std::fs::remove_dir_all(&dir).ok();
    }
}
