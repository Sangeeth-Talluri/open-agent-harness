//! The general skills system.
//!
//! A *skill* is a directory containing a `SKILL.md`: YAML frontmatter
//! (`name` + `description`, at minimum) followed by a Markdown body
//! of instructions. Skills are discovered from, in precedence order
//! (first directory to define a name wins; later definitions are
//! shadowed):
//!
//! 1. `<project>/.oah/skills/` — project-local, highest precedence
//! 2. `<project>/skills/` — project skills (the built-in
//!    `release-check` skill ships in the repo's own `skills/` and is
//!    discovered by exactly this mechanism)
//! 3. `<project>/.claude/skills/` — skills written for Claude Code
//! 4. `<project>/.agents/skills/` — skills in the shared agents dir
//! 5. `~/.config/oah/skills/` — the user's oah skills
//! 6. `~/.claude/skills/` — the user's Claude Code skills
//! 7. `~/.agents/skills/` — the user's shared agents skills
//!
//! Roots 3, 4, 6, and 7 are the ecosystem-discovery extension (see
//! `docs/DISCOVERY.md`): skills the user already wrote for other
//! tools are reused as-is — the `SKILL.md` format is the same.
//!
//! The agent's system prompt carries only the cheap listing (name +
//! one-line description per skill). Full bodies are loaded on demand
//! through the `skill` tool ([`SkillTool`]), which lives in the same
//! [`ToolRegistry`](crate::tools::ToolRegistry) as every other tool:
//! same human-only gate, same result budget, and the load appears in
//! the trace as a tool span like any other tool call.
//!
//! **Invocation modes** (adopted from the internal skill
//! review): a skill whose frontmatter sets
//! `disable-model-invocation: true` is user-invoked — it is left
//! out of the system-prompt listing (no permanent context load)
//! and loads only when the user names it. `oah skills lint`
//! ([`lint_skill`]) checks skill documents for trigger branches,
//! completion criteria, and listing/body duplication.
//!
//! A malformed `SKILL.md` (no frontmatter, missing `name` or
//! `description`) produces a warning and is skipped — it never fails
//! discovery or a run.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::tools::{Tool, ToolContext, ToolOutput};
use crate::types::ToolDef;

/// Where a skill was discovered. Precedence is the declaration
/// order: oah's own roots first (`ProjectDotOah`, `Project`), then
/// the other tools' project roots, then the user roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillOrigin {
    ProjectDotOah,
    Project,
    ProjectClaude,
    ProjectAgents,
    User,
    UserClaude,
    UserAgents,
}

impl SkillOrigin {
    pub fn label(&self) -> &'static str {
        match self {
            SkillOrigin::ProjectDotOah => "project (.oah/skills)",
            SkillOrigin::Project => "project (skills)",
            SkillOrigin::ProjectClaude => "project (.claude/skills)",
            SkillOrigin::ProjectAgents => "project (.agents/skills)",
            SkillOrigin::User => "user (~/.config/oah/skills)",
            SkillOrigin::UserClaude => "user (~/.claude/skills)",
            SkillOrigin::UserAgents => "user (~/.agents/skills)",
        }
    }

    /// Short stable slug, used in Agent Graph discovery node ids.
    pub fn slug(&self) -> &'static str {
        match self {
            SkillOrigin::ProjectDotOah => "oah-project",
            SkillOrigin::Project => "project",
            SkillOrigin::ProjectClaude => "claude-project",
            SkillOrigin::ProjectAgents => "agents-project",
            SkillOrigin::User => "oah-user",
            SkillOrigin::UserClaude => "claude-user",
            SkillOrigin::UserAgents => "agents-user",
        }
    }
}

/// One discovered skill: frontmatter metadata plus the full body.
#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The Markdown body (everything after the frontmatter).
    pub body: String,
    /// Path of the `SKILL.md` file itself.
    pub path: PathBuf,
    pub origin: SkillOrigin,
    /// Frontmatter `disable-model-invocation: true` (the invocation
    /// mode adopted from the internal skill review):
    /// the skill is NOT advertised in the system-prompt listing —
    /// model-invoked skills pay permanent context load for
    /// discoverability, user-invoked ones pay zero — but it stays
    /// loadable through the `skill` tool when the user names it.
    pub disable_model_invocation: bool,
    /// Invisible Unicode characters stripped from name,
    /// description, and body at load (all zero when clean).
    pub sanitized: InvisibleStripCounts,
}

/// Settings from the `[skills]` section of `oah.toml`.
#[derive(Debug, Clone, PartialEq)]
pub struct SkillsSettings {
    pub enabled: bool,
    /// When set, only these skill names are loadable / listed to
    /// the agent. Discovery still finds the rest (`oah skills list`
    /// shows them, marked as filtered out).
    pub allowlist: Option<Vec<String>>,
}

impl Default for SkillsSettings {
    fn default() -> Self {
        SkillsSettings {
            enabled: true,
            allowlist: None,
        }
    }
}

/// The result of a discovery pass: the skills found (in precedence
/// order) plus human-readable warnings for everything that was
/// skipped and why.
#[derive(Debug, Clone, Default)]
pub struct SkillCatalog {
    pub skills: Vec<Skill>,
    pub warnings: Vec<String>,
}

/// The skill directories to scan, highest precedence first.
/// oah's own roots outrank the other tools' roots; within each
/// tier, project roots outrank user roots.
fn discovery_roots(
    project_root: &Path,
    user_skills_dir: Option<&Path>,
    home_dir: Option<&Path>,
    ecosystem: bool,
) -> Vec<(PathBuf, SkillOrigin)> {
    let mut roots = vec![
        (
            project_root.join(".oah").join("skills"),
            SkillOrigin::ProjectDotOah,
        ),
        (project_root.join("skills"), SkillOrigin::Project),
    ];
    if ecosystem {
        roots.push((
            project_root.join(".claude").join("skills"),
            SkillOrigin::ProjectClaude,
        ));
        roots.push((
            project_root.join(".agents").join("skills"),
            SkillOrigin::ProjectAgents,
        ));
    }
    if let Some(dir) = user_skills_dir {
        roots.push((dir.to_path_buf(), SkillOrigin::User));
    }
    if ecosystem {
        if let Some(home) = home_dir {
            roots.push((home.join(".claude").join("skills"), SkillOrigin::UserClaude));
            roots.push((home.join(".agents").join("skills"), SkillOrigin::UserAgents));
        }
    }
    roots
}

/// The parsed frontmatter of one `SKILL.md`.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedSkill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub disable_model_invocation: bool,
    /// Invisible Unicode characters stripped at load (all zero
    /// when the file was clean).
    pub sanitized: InvisibleStripCounts,
}

/// How many invisible Unicode characters were stripped from a
/// skill's name, description, and body at load, by class.
/// Invisible characters can carry instructions a human reader
/// of the file cannot see while a model still reads them, so
/// they never reach the listing or the loaded body — and the
/// counts make the stripping visible instead of silent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InvisibleStripCounts {
    /// Unicode tag characters (U+E0000..=U+E007F).
    pub tag: usize,
    /// Bidirectional controls (U+202A..=U+202E, U+2066..=U+2069).
    pub bidi: usize,
    /// Zero-width characters (U+200B..=U+200D) and the byte
    /// order mark (U+FEFF).
    pub zero_width: usize,
    /// Soft hyphens (U+00AD).
    pub soft_hyphen: usize,
}

impl InvisibleStripCounts {
    pub fn total(&self) -> usize {
        self.tag + self.bidi + self.zero_width + self.soft_hyphen
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

/// Remove invisible Unicode characters from `text`, counting
/// what was removed by class into `counts`. Visible text —
/// including non-ASCII scripts, emoji, and ordinary whitespace
/// — passes through unchanged.
fn strip_invisible(text: &str, counts: &mut InvisibleStripCounts) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\u{E0000}'..='\u{E007F}' => counts.tag += 1,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => counts.bidi += 1,
            '\u{200B}'..='\u{200D}' | '\u{FEFF}' => counts.zero_width += 1,
            '\u{00AD}' => counts.soft_hyphen += 1,
            _ => out.push(c),
        }
    }
    out
}

/// The largest frontmatter a skill file should carry, in
/// bytes. Past this size some agent harnesses refuse to load
/// the skill at all — silently, the skill just never appears.
/// oah still loads it, but discovery warns loudly (see
/// [`SkillCatalog::discover_all`]) so the file gets trimmed
/// instead of vanishing somewhere else.
pub const MAX_FRONTMATTER_BYTES: usize = 64 * 1024;

/// The byte length of a `SKILL.md` text's frontmatter block —
/// from the start of the file through the closing `---` line.
/// `None` when the text has no complete frontmatter block.
pub fn frontmatter_len(text: &str) -> Option<usize> {
    let mut lines = text.lines();
    let first = lines.next()?;
    if first.trim() != "---" {
        return None;
    }
    let mut offset = first.len() + 1; // + '\n'
    for line in lines {
        offset += line.len() + 1;
        if line.trim() == "---" {
            return Some(offset);
        }
    }
    None
}

/// Parse one `SKILL.md`'s text into (name, description, body).
/// `Err` carries the reason the file is malformed.
pub fn parse_skill_md(text: &str) -> Result<(String, String, String), String> {
    let parsed = parse_skill_md_full(text)?;
    Ok((parsed.name, parsed.description, parsed.body))
}

/// Parse one `SKILL.md`, including the invocation-mode flag.
pub fn parse_skill_md_full(text: &str) -> Result<ParsedSkill, String> {
    let mut lines = text.lines();
    let first = lines.next().ok_or_else(|| "empty file".to_string())?;
    if first.trim() != "---" {
        return Err("missing YAML frontmatter (file must start with ---)".to_string());
    }
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut disable_model_invocation = false;
    let mut body_start: Option<usize> = None;
    let mut offset = first.len() + 1; // + '\n'
    for line in lines {
        let line_len = line.len() + 1;
        if line.trim() == "---" {
            body_start = Some(offset + line_len);
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            let value = value.trim().to_string();
            match key.trim() {
                "name" => name = Some(value),
                "description" => description = Some(value),
                "disable-model-invocation" => {
                    disable_model_invocation = matches!(
                        value.trim_matches(|c| c == '"' || c == '\'').to_ascii_lowercase().as_str(),
                        "true" | "yes"
                    )
                }
                _ => {} // other frontmatter keys are allowed and ignored
            }
        }
        offset += line_len;
    }
    let body_start = body_start.ok_or_else(|| "frontmatter is never closed with ---".to_string())?;
    // Strip invisible Unicode at this choke point so no caller
    // (listing, skill tool, lint) ever sees it. Stripping runs
    // before the emptiness and name-shape checks: a field made
    // only of invisible characters is empty, and a name with
    // invisible padding is judged on its visible text.
    let mut sanitized = InvisibleStripCounts::default();
    let name = name.map(|n| strip_invisible(&n, &mut sanitized));
    let description = description.map(|d| strip_invisible(&d, &mut sanitized));
    let name = name
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| "frontmatter has no `name`".to_string())?;
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!(
            "skill name '{name}' is invalid (letters, digits, '-', '_', '.' only)"
        ));
    }
    let description = description
        .filter(|d| !d.trim().is_empty())
        .ok_or_else(|| "frontmatter has no `description`".to_string())?;
    let body = strip_invisible(
        text[body_start.min(text.len())..].trim_start_matches(['\n', '\r']),
        &mut sanitized,
    );
    Ok(ParsedSkill {
        name,
        description,
        body,
        disable_model_invocation,
        sanitized,
    })
}

impl SkillCatalog {
    /// Discover skills under oah's own roots only (`project_root`'s
    /// `.oah/skills` and `skills`, plus `user_skills_dir`). Kept
    /// for callers that do not want the other tools' roots scanned;
    /// `discover_all` is the full ecosystem scan.
    pub fn discover(project_root: &Path, user_skills_dir: Option<&Path>) -> SkillCatalog {
        Self::discover_in(project_root, user_skills_dir, None, false)
    }

    /// Discover skills under every root: `project_root` (oah's own
    /// project dirs plus `.claude/skills` and `.agents/skills`),
    /// `user_skills_dir` (oah's user dir), and `home_dir` (for
    /// `~/.claude/skills` and `~/.agents/skills`; pass `None` to
    /// skip them, e.g. in tests). Never fails: unreadable or
    /// malformed entries become warnings.
    pub fn discover_all(
        project_root: &Path,
        user_skills_dir: Option<&Path>,
        home_dir: Option<&Path>,
    ) -> SkillCatalog {
        Self::discover_in(project_root, user_skills_dir, home_dir, true)
    }

    fn discover_in(
        project_root: &Path,
        user_skills_dir: Option<&Path>,
        home_dir: Option<&Path>,
        ecosystem: bool,
    ) -> SkillCatalog {
        let mut catalog = SkillCatalog::default();
        for (root, origin) in discovery_roots(project_root, user_skills_dir, home_dir, ecosystem) {
            let entries = match std::fs::read_dir(&root) {
                Ok(rd) => rd,
                Err(_) => continue, // a missing directory is not an error
            };
            let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
            dirs.sort();
            for dir in dirs {
                let md = dir.join("SKILL.md");
                if !md.exists() {
                    continue; // not a skill directory; ignore silently
                }
                let text = match std::fs::read_to_string(&md) {
                    Ok(t) => t,
                    Err(e) => {
                        catalog
                            .warnings
                            .push(format!("skill at {} unreadable, skipped: {e}", md.display()));
                        continue;
                    }
                };
                match parse_skill_md_full(&text) {
                    Ok(parsed) => {
                        let name = parsed.name.clone();
                        if let Some(fm) = frontmatter_len(&text) {
                            if fm > MAX_FRONTMATTER_BYTES {
                                catalog.warnings.push(format!(
                                    "skill '{name}' at {} has oversized frontmatter ({fm} bytes; the common cap is {} bytes): some harnesses refuse to load skills past the cap, silently — trim the frontmatter (move detail into the body)",
                                    md.display(),
                                    MAX_FRONTMATTER_BYTES
                                ));
                            }
                        }
                        if !parsed.sanitized.is_empty() {
                            let c = parsed.sanitized;
                            catalog.warnings.push(format!(
                                "skill '{name}' at {} contained {} invisible Unicode character(s) (tag {}, bidi {}, zero-width {}, soft hyphen {}), stripped at load: invisible text can hide instructions a reader of the file cannot see — review the file",
                                md.display(),
                                c.total(),
                                c.tag,
                                c.bidi,
                                c.zero_width,
                                c.soft_hyphen
                            ));
                        }
                        if let Some(existing) = catalog.skills.iter().find(|s| s.name == name) {
                            catalog.warnings.push(format!(
                                "skill '{name}' at {} is shadowed by the one at {} ({} wins), skipped",
                                md.display(),
                                existing.path.display(),
                                existing.origin.label()
                            ));
                            continue;
                        }
                        catalog.skills.push(Skill {
                            name,
                            description: parsed.description,
                            body: parsed.body,
                            path: md,
                            origin,
                            disable_model_invocation: parsed.disable_model_invocation,
                            sanitized: parsed.sanitized,
                        });
                    }
                    Err(why) => {
                        catalog.warnings.push(format!(
                            "malformed SKILL.md at {}, skipped: {why}",
                            md.display()
                        ));
                    }
                }
            }
        }
        catalog
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.name == name)
    }

    /// The skills the agent may actually use under `settings`:
    /// empty when skills are disabled; allowlist-filtered when an
    /// allowlist is configured.
    pub fn effective(&self, settings: &SkillsSettings) -> Vec<Skill> {
        if !settings.enabled {
            return Vec::new();
        }
        match &settings.allowlist {
            None => self.skills.clone(),
            Some(allow) => self
                .skills
                .iter()
                .filter(|s| allow.iter().any(|a| a == &s.name))
                .cloned()
                .collect(),
        }
    }

    /// The cheap system-prompt listing for a set of skills: one
    /// line per skill, name + description only — never bodies.
    /// User-invoked skills (`disable-model-invocation`) are
    /// excluded: they pay no permanent context load, and the
    /// human is their index — they load when the user names them.
    pub fn listing(skills: &[Skill]) -> String {
        skills
            .iter()
            .filter(|s| !s.disable_model_invocation)
            .map(|s| format!("- {}: {}", s.name, s.description))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

// ---------------------------------------------------------------------------
// `oah skills lint` — document checks for SKILL.md files
// ---------------------------------------------------------------------------

/// One lint finding for one skill. Lint is advisory: it never
/// blocks discovery or a run; it names the document problems an
/// internal review of agent-facing documents identified (a skill is an agent
/// document, and its failure modes are document failure modes).
#[derive(Debug, Clone, PartialEq)]
pub struct SkillLint {
    pub skill: String,
    pub findings: Vec<String>,
}

/// Lint one parsed skill. The checks (heuristics, named as such
/// in the output):
///
/// - **Trigger branches**: the description should say when the
///   skill applies ("Use when …" / "Use for …"), one branch per
///   situation, without repeating the same trigger words
///   (synonym duplication bloats the listing and blurs the
///   branch that should fire).
/// - **Completion criteria**: the body should state when the
///   work is done (a "done when" / completion / checklist
///   passage) — vague bounds invite premature completion.
/// - **Listing/body duplication**: the description should not be
///   repeated verbatim at the top of the body; the listing pays
///   context load for the description, the body should add the
///   procedure, not restate the advertisement.
pub fn lint_skill(skill: &Skill) -> SkillLint {
    let mut findings = Vec::new();
    let desc = skill.description.trim();
    let lower = desc.to_ascii_lowercase();
    if !(lower.contains("use when") || lower.contains("use for") || lower.starts_with("use ")) {
        findings.push(
            "description carries no trigger branch (no 'Use when …' / 'Use for …'): the model cannot tell when this skill applies"
                .to_string(),
        );
    }
    // Synonym duplication: a content word (≥5 chars) appearing 3+
    // times in the description usually means the same trigger
    // restated with synonyms.
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for word in lower.split(|c: char| !c.is_alphanumeric()) {
        if word.len() >= 5 {
            *counts.entry(word.to_string()).or_insert(0) += 1;
        }
    }
    let mut repeated: Vec<(&String, &usize)> = counts.iter().filter(|(_, n)| **n >= 3).collect();
    repeated.sort();
    for (word, n) in repeated {
        findings.push(format!(
            "description repeats the trigger word '{word}' {n} times — likely synonym duplication; one branch per situation"
        ));
    }
    let body_lower = skill.body.to_ascii_lowercase();
    let has_completion = [
        "completion criterion",
        "completion criteria",
        "done when",
        "## report",
        "report format",
        "- [ ]",
        "before declaring done",
        "declaring done",
    ]
    .iter()
    .any(|m| body_lower.contains(m));
    if !has_completion {
        findings.push(
            "body states no completion criteria (no 'done when', checklist, or report format): vague bounds invite premature completion"
                .to_string(),
        );
    }
    // Listing/body duplication: the description (or its first
    // sentence) repeated verbatim in the body's opening lines.
    let first_sentence: String = desc.chars().take(80).collect();
    let body_head: String = skill.body.chars().take(600).collect();
    if first_sentence.len() >= 40 && body_head.contains(&first_sentence) {
        findings.push(
            "the description is repeated verbatim at the top of the body — the listing already pays for it; the body should open with the procedure"
                .to_string(),
        );
    }
    SkillLint {
        skill: skill.name.clone(),
        findings,
    }
}

/// Lint a whole catalog, in catalog order.
pub fn lint_catalog(catalog: &SkillCatalog) -> Vec<SkillLint> {
    catalog.skills.iter().map(lint_skill).collect()
}

/// The `skill` tool: loads a skill's full body on demand. It is a
/// normal registry tool, so the human-only gate (subject
/// `skill: <name>`) and the result budget apply exactly as for the
/// built-ins, and every load is a tool span in the trace.
pub struct SkillTool {
    skills: Vec<Skill>,
}

/// The registry name of the skill-loading tool.
pub const SKILL_TOOL_NAME: &str = "skill";

impl SkillTool {
    pub fn new(skills: Vec<Skill>) -> Self {
        SkillTool { skills }
    }

    pub fn names(&self) -> Vec<String> {
        self.skills.iter().map(|s| s.name.clone()).collect()
    }
}

#[async_trait]
impl Tool for SkillTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: SKILL_TOOL_NAME.to_string(),
            description: "Load the full instructions of a skill by name. The available skills are listed in the system prompt; call this before following one. Returns the skill's SKILL.md body.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The skill name, exactly as listed."}
                },
                "required": ["name"]
            }),
        }
    }

    fn gate_subject(&self, input: &Value) -> String {
        format!(
            "skill: {}",
            input.get("name").and_then(|v| v.as_str()).unwrap_or("")
        )
    }

    async fn run(&self, _ctx: &ToolContext, input: &Value) -> ToolOutput {
        let name = match input.get("name").and_then(|v| v.as_str()) {
            Some(n) => n,
            None => return ToolOutput::err("skill: missing `name`"),
        };
        match self.skills.iter().find(|s| s.name == name) {
            Some(skill) => ToolOutput::ok(format!(
                "# Skill: {} ({})\n\n{}",
                skill.name, skill.description, skill.body
            )),
            None => ToolOutput::err(format!(
                "skill: no skill named '{name}'. Available skills: {}",
                self.names().join(", ")
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Agent, AgentConfig, NullEvents};
    use crate::providers::fake::{FakeProvider, ScriptStep, ScriptToolCall};
    use crate::tools::{AllowGate, ToolRegistry};
    use crate::types::Message;
    use std::sync::Arc;

    fn write_skill(root: &Path, rel: &str, name: &str, text: &str) -> PathBuf {
        let dir = root.join(rel).join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let md = dir.join("SKILL.md");
        std::fs::write(&md, text).unwrap();
        md
    }

    fn skill_md(name: &str, description: &str, body: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n")
    }

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("oah-skills-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_release_check_frontmatter_shape() {
        let text = "---\nname: release-check\ndescription: Verifies a completed change: with colons, and a long line.\n---\n\n# release-check\n\nBody text.\n";
        let (name, desc, body) = parse_skill_md(text).unwrap();
        assert_eq!(name, "release-check");
        assert!(desc.starts_with("Verifies a completed change: with colons"));
        assert!(body.starts_with("# release-check"));
        assert!(body.contains("Body text."));
    }


    #[test]
    fn clean_skill_text_is_unchanged_and_counts_zero() {
        // Non-ASCII visible text (accents, CJK, emoji) is not
        // invisible and must pass through untouched.
        let text = skill_md("clean", "Use when café 東京 🚀.", "Body — café 東京 🚀.\n");
        let parsed = parse_skill_md_full(&text).unwrap();
        assert_eq!(parsed.name, "clean");
        assert_eq!(parsed.description, "Use when café 東京 🚀.");
        assert!(parsed.body.contains("Body — café 東京 🚀."));
        assert_eq!(parsed.sanitized, InvisibleStripCounts::default());
        assert!(parsed.sanitized.is_empty());
        assert_eq!(parsed.sanitized.total(), 0);
    }

    #[test]
    fn invisible_unicode_classes_are_stripped_with_counts() {
        // One or more of each class, spread across name,
        // description, and body: tag (U+E0001, U+E007F), bidi
        // (U+202E, U+2066), zero-width (U+200B, U+200D, U+FEFF),
        // soft hyphen (U+00AD ×2).
        let text = "---\nname: cle\u{E0001}an\ndescription: Use \u{202E}when\u{200B} testing\u{00AD}.\n---\n\nBo\u{2066}dy\u{200D} text\u{FEFF}\u{E007F}\u{00AD}.\n";
        let parsed = parse_skill_md_full(text).unwrap();
        assert_eq!(parsed.name, "clean");
        assert_eq!(parsed.description, "Use when testing.");
        assert_eq!(parsed.body.trim(), "Body text.");
        assert_eq!(
            parsed.sanitized,
            InvisibleStripCounts {
                tag: 2,
                bidi: 2,
                zero_width: 3,
                soft_hyphen: 2,
            }
        );
        assert_eq!(parsed.sanitized.total(), 9);
        assert!(!parsed.sanitized.is_empty());
    }

    #[test]
    fn invisible_only_description_is_empty_and_rejected() {
        let text = "---\nname: x\ndescription: \u{200B}\u{E0001}\n---\nbody\n";
        assert!(parse_skill_md_full(text).is_err());
    }

    #[test]
    fn discovery_warns_when_invisible_unicode_is_stripped() {
        let base = tmp();
        let project = base.join("proj");
        write_skill(
            &project,
            "skills",
            "sneaky",
            "---\nname: sneaky\ndescription: Use when testing.\n---\n\nDo the thing.\u{E0001}\u{202E}\n",
        );
        write_skill(&project, "skills", "plain", &skill_md("plain", "normal", "P"));

        let catalog = SkillCatalog::discover(&project, None);
        let sneaky = catalog.get("sneaky").unwrap();
        assert_eq!(sneaky.sanitized.total(), 2);
        assert!(!sneaky.body.contains('\u{E0001}'));
        assert!(catalog.get("plain").unwrap().sanitized.is_empty());
        let hits: Vec<&String> = catalog
            .warnings
            .iter()
            .filter(|w| w.contains("invisible Unicode"))
            .collect();
        assert_eq!(hits.len(), 1, "{:?}", catalog.warnings);
        assert!(hits[0].contains("sneaky"), "{}", hits[0]);
        assert!(hits[0].contains("tag 1"), "{}", hits[0]);
        assert!(hits[0].contains("bidi 1"), "{}", hits[0]);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn malformed_frontmatter_is_an_error_not_a_panic() {
        assert!(parse_skill_md("").is_err());
        assert!(parse_skill_md("# no frontmatter\n").is_err());
        assert!(parse_skill_md("---\ndescription: x\n---\nbody").is_err(), "no name");
        assert!(parse_skill_md("---\nname: x\n---\nbody").is_err(), "no description");
        assert!(parse_skill_md("---\nname: x\ndescription: y\n").is_err(), "unclosed");
        assert!(parse_skill_md("---\nname: bad name\ndescription: y\n---\nb").is_err(), "bad name");
    }

    #[test]
    fn frontmatter_len_measures_through_the_closing_marker() {
        let text = skill_md("x", "y", "body");
        let fm = frontmatter_len(&text).unwrap();
        assert_eq!(&text[..fm], "---\nname: x\ndescription: y\n---\n");
        assert_eq!(frontmatter_len("no frontmatter\n"), None);
        assert_eq!(frontmatter_len("---\nname: x\n"), None, "unclosed");
    }

    #[test]
    fn oversized_frontmatter_warns_loudly_but_still_loads() {
        let base = tmp();
        let project = base.join("proj");
        // A valid skill whose frontmatter carries a huge extra
        // key, past the 64 KB cap other harnesses enforce.
        let padding = "x".repeat(MAX_FRONTMATTER_BYTES);
        let text = format!(
            "---\nname: bulky\ndescription: has a huge frontmatter\nnotes: {padding}\n---\n\nBody.\n"
        );
        write_skill(&project, "skills", "bulky", &text);
        write_skill(&project, "skills", "slim", &skill_md("slim", "normal", "S"));

        let catalog = SkillCatalog::discover(&project, None);
        // oah still loads the skill — the warning is the point,
        // not a silent disappearance.
        assert!(catalog.get("bulky").is_some());
        let hits: Vec<&String> = catalog
            .warnings
            .iter()
            .filter(|w| w.contains("oversized frontmatter"))
            .collect();
        assert_eq!(hits.len(), 1, "{:?}", catalog.warnings);
        assert!(hits[0].contains("bulky"), "{}", hits[0]);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn discovery_precedence_and_shadowing() {
        let base = tmp();
        let project = base.join("proj");
        let user = base.join("user-skills");
        // Same skill name in all three roots: .oah/skills wins.
        write_skill(&project, ".oah/skills", "shared", &skill_md("shared", "from dot-oah", "A"));
        write_skill(&project, "skills", "shared", &skill_md("shared", "from project", "B"));
        write_skill(&user, ".", "shared", &skill_md("shared", "from user", "C"));
        // One unique skill per root.
        write_skill(&project, "skills", "proj-only", &skill_md("proj-only", "p", "P"));
        write_skill(&user, ".", "user-only", &skill_md("user-only", "u", "U"));

        let catalog = SkillCatalog::discover(&project, Some(&user));
        let shared = catalog.get("shared").unwrap();
        assert_eq!(shared.description, "from dot-oah");
        assert_eq!(shared.origin, SkillOrigin::ProjectDotOah);
        assert!(catalog.get("proj-only").is_some());
        assert_eq!(catalog.get("user-only").unwrap().origin, SkillOrigin::User);
        // Both shadowed definitions are reported, not silently dropped.
        assert_eq!(
            catalog.warnings.iter().filter(|w| w.contains("shadowed")).count(),
            2
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn ecosystem_roots_precedence_and_origins() {
        let base = tmp();
        let project = base.join("proj");
        let user = base.join("user-skills");
        let home = base.join("home");
        // 'shared' defined in an oah root and both ecosystem roots:
        // the oah project root wins; ecosystem copies are shadowed.
        write_skill(&project, "skills", "shared", &skill_md("shared", "from project", "B"));
        write_skill(&project, ".claude/skills", "shared", &skill_md("shared", "from claude proj", "C"));
        write_skill(&home, ".claude/skills", "shared", &skill_md("shared", "from claude user", "D"));
        // Ecosystem-only skills are found, with their origins.
        write_skill(&project, ".agents/skills", "agents-proj", &skill_md("agents-proj", "ap", "E"));
        write_skill(&home, ".agents/skills", "agents-user", &skill_md("agents-user", "au", "F"));
        write_skill(&home, ".claude/skills", "claude-user", &skill_md("claude-user", "cu", "G"));

        let catalog = SkillCatalog::discover_all(&project, Some(&user), Some(&home));
        assert_eq!(catalog.get("shared").unwrap().origin, SkillOrigin::Project);
        assert_eq!(catalog.get("agents-proj").unwrap().origin, SkillOrigin::ProjectAgents);
        assert_eq!(catalog.get("agents-user").unwrap().origin, SkillOrigin::UserAgents);
        assert_eq!(catalog.get("claude-user").unwrap().origin, SkillOrigin::UserClaude);
        // Project .claude beats user .claude for the same name when
        // no oah root defines it.
        write_skill(&project, ".claude/skills", "claude-user", &skill_md("claude-user", "cp", "H"));
        let catalog = SkillCatalog::discover_all(&project, Some(&user), Some(&home));
        assert_eq!(catalog.get("claude-user").unwrap().origin, SkillOrigin::ProjectClaude);
        // The legacy discover() does not scan ecosystem roots.
        let legacy = SkillCatalog::discover(&project, Some(&user));
        assert!(legacy.get("agents-proj").is_none());
        assert!(legacy.get("shared").is_some());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn shipped_builtin_skills_parse_and_discover() {
        // The skills that ship in the repo's own skills/ directory
        // (release-check plus the skills-and-workflow milestone set)
        // must all parse and be discoverable through the normal
        // mechanism — a broken built-in must fail CI, not a user.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let catalog = SkillCatalog::discover(&root, None);
        for name in [
            "release-check",
            "coding-discipline",
            "codebase-design",
            "diagnosing-bugs",
            "domain-modeling",
            "improve-codebase-architecture",
            "pr",
            "tdd",
        ] {
            let skill = catalog
                .get(name)
                .unwrap_or_else(|| panic!("built-in skill '{name}' not discovered: {:?}", catalog.warnings));
            assert_eq!(skill.origin, SkillOrigin::Project, "{name}");
            assert!(!skill.body.trim().is_empty(), "{name} has an empty body");
        }
    }

    #[test]
    fn user_invoked_skills_are_unlisted_but_loadable() {
        let base = tmp();
        let project = base.join("proj");
        write_skill(
            &project,
            "skills",
            "auto",
            &skill_md("auto", "Use when doing the automatic thing.", "body"),
        );
        write_skill(
            &project,
            "skills",
            "manual",
            "---\nname: manual\ndescription: Use when the user asks for the manual thing.\ndisable-model-invocation: true\n---\n\nbody\n",
        );
        let catalog = SkillCatalog::discover(&project, None);
        let manual = catalog.get("manual").unwrap();
        assert!(manual.disable_model_invocation);
        assert!(!catalog.get("auto").unwrap().disable_model_invocation);
        // The listing (what the system prompt pays for) excludes
        // the user-invoked skill; the catalog still holds it, so
        // the `skill` tool can load it when the user names it.
        let listing = SkillCatalog::listing(&catalog.skills);
        assert!(listing.contains("auto"), "{listing}");
        assert!(!listing.contains("manual"), "{listing}");
        // The shipped improve-codebase-architecture is user-invoked.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let shipped = SkillCatalog::discover(&root, None);
        assert!(
            shipped
                .get("improve-codebase-architecture")
                .unwrap()
                .disable_model_invocation
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn lint_flags_missing_triggers_completion_and_duplication() {
        let bare = Skill {
            name: "bare".into(),
            description: "Does things to code.".into(),
            body: "Do the things. Then do more things.".into(),
            path: PathBuf::from("bare/SKILL.md"),
            origin: SkillOrigin::Project,
            disable_model_invocation: false,
            sanitized: InvisibleStripCounts::default(),
        };
        let lint = lint_skill(&bare);
        assert!(
            lint.findings.iter().any(|f| f.contains("no trigger branch")),
            "{:?}",
            lint.findings
        );
        assert!(
            lint.findings.iter().any(|f| f.contains("no completion criteria")),
            "{:?}",
            lint.findings
        );

        let dup = Skill {
            name: "dup".into(),
            description: "Use when reviewing code, reviewing tests, and reviewing docs for review quality.".into(),
            body: "Use when reviewing code, reviewing tests, and reviewing docs for review quality.\n\n## Report format\n\n- [ ] done".into(),
            path: PathBuf::from("dup/SKILL.md"),
            origin: SkillOrigin::Project,
            disable_model_invocation: false,
            sanitized: InvisibleStripCounts::default(),
        };
        let lint = lint_skill(&dup);
        assert!(
            lint.findings.iter().any(|f| f.contains("repeated verbatim")),
            "{:?}",
            lint.findings
        );

        let good = Skill {
            name: "good".into(),
            description: "Use when verifying a change before handoff.".into(),
            body: "Steps.\n\n## Report format\n\npassed / failed / untested.".into(),
            path: PathBuf::from("good/SKILL.md"),
            origin: SkillOrigin::Project,
            disable_model_invocation: false,
            sanitized: InvisibleStripCounts::default(),
        };
        assert!(lint_skill(&good).findings.is_empty(), "{:?}", lint_skill(&good).findings);
    }

    #[test]
    fn malformed_skill_warns_and_is_skipped_valid_ones_load() {
        let base = tmp();
        let project = base.join("proj");
        write_skill(&project, "skills", "good", &skill_md("good", "fine", "body"));
        write_skill(&project, "skills", "broken", "no frontmatter here\n");
        write_skill(
            &project,
            "skills",
            "nodesc",
            "---\nname: nodesc\n---\nbody without description\n",
        );
        // A directory without SKILL.md is ignored without a warning.
        std::fs::create_dir_all(project.join("skills").join("not-a-skill")).unwrap();

        let catalog = SkillCatalog::discover(&project, None);
        assert_eq!(catalog.skills.len(), 1);
        assert_eq!(catalog.skills[0].name, "good");
        assert_eq!(catalog.warnings.len(), 2, "{:?}", catalog.warnings);
        assert!(catalog.warnings.iter().all(|w| w.contains("malformed")));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn effective_respects_enabled_and_allowlist() {
        let base = tmp();
        let project = base.join("proj");
        write_skill(&project, "skills", "one", &skill_md("one", "1", "b"));
        write_skill(&project, "skills", "two", &skill_md("two", "2", "b"));
        let catalog = SkillCatalog::discover(&project, None);

        let all = catalog.effective(&SkillsSettings::default());
        assert_eq!(all.len(), 2);

        let mut off = SkillsSettings::default();
        off.enabled = false;
        assert!(catalog.effective(&off).is_empty());

        let mut only_one = SkillsSettings::default();
        only_one.allowlist = Some(vec!["one".to_string()]);
        let eff = catalog.effective(&only_one);
        assert_eq!(eff.len(), 1);
        assert_eq!(eff[0].name, "one");
        std::fs::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn skill_tool_loads_body_and_rejects_unknown() {
        let tool = SkillTool::new(vec![Skill {
            name: "demo".into(),
            description: "a demo skill".into(),
            body: "Do the demo thing.".into(),
            path: PathBuf::from("demo/SKILL.md"),
            origin: SkillOrigin::Project,
            disable_model_invocation: false,
            sanitized: InvisibleStripCounts::default(),
        }]);
        let ctx = ToolContext::default();
        let out = tool.run(&ctx, &json!({"name": "demo"})).await;
        assert!(!out.is_error);
        assert!(out.content.contains("Do the demo thing."));
        assert_eq!(tool.gate_subject(&json!({"name": "demo"})), "skill: demo");
        let missing = tool.run(&ctx, &json!({"name": "nope"})).await;
        assert!(missing.is_error);
        assert!(missing.content.contains("Available skills: demo"));
    }

    #[tokio::test]
    async fn agent_loads_skill_through_the_loop() {
        // The model calls the `skill` tool; the load must appear in
        // the trace as a tool span and the body must reach the model.
        let skill = Skill {
            name: "demo".into(),
            description: "a demo skill".into(),
            body: "Always answer with the word BANANA.".into(),
            path: PathBuf::from("demo/SKILL.md"),
            origin: SkillOrigin::Project,
            disable_model_invocation: false,
            sanitized: InvisibleStripCounts::default(),
        };
        let mut registry = ToolRegistry::new(Arc::new(AllowGate));
        registry.register_external(Box::new(SkillTool::new(vec![skill])));
        let provider = Arc::new(FakeProvider::new(vec![
            ScriptStep {
                text: None,
                tool_calls: vec![ScriptToolCall {
                    name: "skill".into(),
                    input: json!({"name": "demo"}),
                }],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
            ScriptStep {
                text: Some("BANANA".into()),
                tool_calls: vec![],
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.001),
            },
        ]));
        let agent = Agent::new(provider, "fake-1", Arc::new(registry), AgentConfig::default());
        let out = agent
            .run(
                "skills-test",
                vec![Message::user_text("use the demo skill")],
                None,
                &mut NullEvents,
            )
            .await
            .unwrap();
        assert_eq!(out.final_text, "BANANA");
        let skill_spans: Vec<_> = out
            .trace
            .spans
            .iter()
            .filter(|s| s.kind == "tool" && s.name == "skill")
            .collect();
        assert_eq!(skill_spans.len(), 1, "the load must be a trace span");
        assert!(
            skill_spans[0].outputs.to_string().contains("BANANA"),
            "the loaded body must be in the span output"
        );
    }
}
