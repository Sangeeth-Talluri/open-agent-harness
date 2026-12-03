//! Harness configuration (`oah.toml`).
//!
//! Loaded from `./oah.toml` first, then `~/.config/oah/config.toml`.
//! Every field is optional; CLI flags override the file.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::agent::AgentConfig;
use crate::verify::CheckDef;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    /// Explicit API key (lowest-friction, least preferred — prefer
    /// env vars or the credential store). Treated as a secret.
    pub api_key: Option<String>,
    pub max_steps: Option<usize>,
    pub max_consecutive_errors: Option<usize>,
    pub token_budget: Option<u64>,
    pub cost_budget_usd: Option<f64>,
    pub context_cap_tokens: Option<u64>,
    pub subagent_context_cap_tokens: Option<u64>,
    pub require_spec: Option<bool>,
    pub spec_file: Option<String>,
    /// Replace the default human-only list when set.
    pub human_only: Option<Vec<String>>,
    /// Added to the human-only list.
    #[serde(default)]
    pub human_only_extra: Vec<String>,
    pub critic: Option<CriticSection>,
    pub eval: Option<EvalSection>,
    pub skills: Option<SkillsSection>,
    pub azure: Option<AzureSection>,
    #[serde(default)]
    pub checks: Vec<CheckDef>,
    /// MCP servers to connect at startup (see `tools::mcp`).
    /// ```toml
    /// [[mcp.servers]]
    /// name = "filesystem"
    /// command = "npx"
    /// args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
    /// ```
    #[serde(default)]
    pub mcp: McpSection,
    /// Path the config was loaded from (not serialized).
    #[serde(skip)]
    pub loaded_from: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpSection {
    #[serde(default)]
    pub servers: Vec<crate::tools::mcp::McpServerConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CriticSection {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub blocking: bool,
    #[serde(default)]
    pub allow_same_family: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillsSection {
    /// Master switch for the skills system (default true).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When set, only these skill names are loadable by the agent.
    #[serde(default)]
    pub allowlist: Option<Vec<String>>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AzureSection {
    /// Resource endpoint, e.g. https://my-resource.openai.azure.com
    pub endpoint: Option<String>,
    pub deployment: Option<String>,
    pub api_version: Option<String>,
}

pub fn candidate_paths() -> Vec<PathBuf> {
    let mut out = vec![PathBuf::from("oah.toml")];
    if let Ok(dir) = crate::auth::config_dir() {
        out.push(dir.join("config.toml"));
    }
    out
}

pub fn load() -> Result<Config> {
    for path in candidate_paths() {
        if path.exists() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading config {}", path.display()))?;
            let mut cfg: Config = toml::from_str(&text)
                .with_context(|| format!("parsing config {}", path.display()))?;
            cfg.loaded_from = Some(path);
            return Ok(cfg);
        }
    }
    Ok(Config::default())
}

impl Config {
    /// Merge this file config into an AgentConfig.
    pub fn apply_to(&self, agent: &mut AgentConfig) {
        if let Some(v) = self.max_steps {
            agent.max_steps = v;
        }
        if let Some(v) = self.max_consecutive_errors {
            agent.max_consecutive_errors = v;
        }
        if let Some(v) = self.token_budget {
            agent.token_budget = Some(v);
        }
        if let Some(v) = self.cost_budget_usd {
            agent.cost_budget_usd = Some(v);
        }
        if let Some(v) = self.context_cap_tokens {
            agent.context_cap_tokens = v;
        }
        if let Some(v) = self.subagent_context_cap_tokens {
            agent.subagent_context_cap_tokens = v;
        }
        if let Some(v) = self.require_spec {
            agent.require_spec = v;
        }
    }

    /// The `[skills]` section as runtime settings (defaults:
    /// enabled, no allowlist).
    pub fn skills_settings(&self) -> crate::skills::SkillsSettings {
        match &self.skills {
            Some(s) => crate::skills::SkillsSettings {
                enabled: s.enabled,
                allowlist: s.allowlist.clone(),
            },
            None => crate::skills::SkillsSettings::default(),
        }
    }

    pub fn human_only_list(&self) -> Vec<String> {
        let mut list = self
            .human_only
            .clone()
            .unwrap_or_else(crate::tools::default_human_only);
        list.extend(self.human_only_extra.iter().cloned());
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_server_defaults() {
        let text = r#"
[[mcp.servers]]
name = "fs"
command = "server-fs"
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.mcp.servers.len(), 1);
        let srv = &cfg.mcp.servers[0];
        assert!(srv.args.is_empty());
        assert!(srv.env.is_empty());
        assert_eq!(srv.timeout_secs, 30);
        let empty: Config = toml::from_str("").unwrap();
        assert!(empty.mcp.servers.is_empty());
    }

    #[test]
    fn skills_section_parses_and_defaults() {
        // Absent section: enabled, no allowlist.
        let cfg: Config = toml::from_str("").unwrap();
        let s = cfg.skills_settings();
        assert!(s.enabled);
        assert_eq!(s.allowlist, None);
        // Present with only an allowlist: enabled defaults to true.
        let cfg: Config = toml::from_str("[skills]\nallowlist = [\"release-check\"]\n").unwrap();
        let s = cfg.skills_settings();
        assert!(s.enabled);
        assert_eq!(s.allowlist, Some(vec!["release-check".to_string()]));
        // Explicitly disabled.
        let cfg: Config = toml::from_str("[skills]\nenabled = false\n").unwrap();
        assert!(!cfg.skills_settings().enabled);
    }

    #[test]
    fn parses_full_config() {
        let text = r#"
provider = "anthropic"
model = "claude-sonnet-4-5"
max_steps = 25
token_budget = 100000
human_only_extra = ["make deploy"]

[critic]
provider = "openai"
model = "gpt-5"
blocking = true

[[checks]]
name = "tests"
command = "cargo test"
min_checked = 1

[[mcp.servers]]
name = "stub"
command = "mcp-stub"
args = ["--fast"]
timeout_secs = 10

[mcp.servers.env]
MCP_STUB_MODE = "test"
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.provider.as_deref(), Some("anthropic"));
        assert_eq!(cfg.max_steps, Some(25));
        assert_eq!(cfg.checks.len(), 1);
        assert_eq!(cfg.checks[0].name, "tests");
        assert_eq!(cfg.mcp.servers.len(), 1);
        let srv = &cfg.mcp.servers[0];
        assert_eq!(srv.name, "stub");
        assert_eq!(srv.command, "mcp-stub");
        assert_eq!(srv.args, vec!["--fast".to_string()]);
        assert_eq!(srv.timeout_secs, 10);
        assert_eq!(srv.env.get("MCP_STUB_MODE").map(|s| s.as_str()), Some("test"));
        let critic = cfg.critic.clone().unwrap();
        assert!(critic.blocking);
        let mut agent = AgentConfig::default();
        cfg.apply_to(&mut agent);
        assert_eq!(agent.max_steps, 25);
        assert_eq!(agent.token_budget, Some(100000));
        assert!(cfg.human_only_list().iter().any(|p| p == "make deploy"));
        assert!(cfg.human_only_list().iter().any(|p| p == "git push"));
    }
}
