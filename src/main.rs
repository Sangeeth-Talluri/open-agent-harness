//! `oah` — the OpenAgentHarness CLI.
//!
//! Commands: run, chat, auth (login/status/list/logout/set-key),
//! doctor, verify, models.

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;

use open_agent_harness::agent::{
    validate_critic, Agent, AgentConfig, CriticConfig, EventSink,
};
use open_agent_harness::auth::{
    self, CredentialStore, Resolver, Source, StoredCredential,
};
use open_agent_harness::provider::{build_provider, Provider, ProviderConfig};
use open_agent_harness::providers::fake::FakeProvider;
use open_agent_harness::session::{self, SessionWriter};
use open_agent_harness::spec;
use open_agent_harness::tools::{
    AllowGate, Approval, ApprovalGate, DenyGate, ToolContext, ToolRegistry,
};
use open_agent_harness::types::Message;

#[derive(Parser)]
#[command(name = "oah", version, about = "OpenAgentHarness — a Rust agent harness for every major LLM")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run one task through the agent loop.
    Run(RunArgs),
    /// Interactive chat (REPL) with session persistence.
    Chat(RunArgs),
    /// Manage credentials.
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Check the local setup: config, credentials, git.
    Doctor,
    /// Run the configured honest checks, optionally with the revert test.
    Verify {
        /// Also run the revert test (checks must fail without the change).
        #[arg(long)]
        revert_test: bool,
        /// Working directory to verify.
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// List providers, models, families, and auth status.
    Models {
        #[arg(long)]
        provider: Option<String>,
    },
}

#[derive(clap::Args)]
struct RunArgs {
    /// The task (for `run`). For `chat`, an optional opening message.
    task: Option<String>,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    base_url: Option<String>,
    /// Spec file that governs the task (also satisfies the spec gate).
    #[arg(long)]
    spec: Option<PathBuf>,
    /// Refuse to run without a spec.
    #[arg(long)]
    require_spec: bool,
    #[arg(long)]
    max_steps: Option<usize>,
    #[arg(long)]
    budget_tokens: Option<u64>,
    #[arg(long)]
    budget_cost: Option<f64>,
    /// Session file (default: a new file in the sessions directory).
    #[arg(long)]
    session: Option<PathBuf>,
    /// Resume an existing session file (loads its messages).
    #[arg(long)]
    resume: Option<PathBuf>,
    /// Where to write the OpenAgentEval-format trace (default: traces dir).
    #[arg(long)]
    trace_out: Option<PathBuf>,
    /// Stream the model's text as it arrives (providers that support it).
    #[arg(long)]
    stream: bool,
    /// Approve human-only actions without asking (dangerous; off by default).
    #[arg(long)]
    approve_all: bool,
    /// Ask before human-only actions (default in chat; in `run` the default is deny).
    #[arg(long)]
    ask: bool,
    /// Working directory for tools.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Script file for the fake provider (--provider fake).
    #[arg(long)]
    script: Option<PathBuf>,
}

#[derive(Subcommand)]
enum AuthAction {
    /// Log in: OAuth (PKCE) for anthropic / openai-codex / gemini,
    /// or store an API key for the other providers.
    Login {
        provider: String,
        /// Authorization code (skip the interactive paste prompt).
        #[arg(long)]
        code: Option<String>,
    },
    /// Show where each provider's credential comes from (never the secret).
    Status { provider: Option<String> },
    /// List providers with any stored credential.
    List,
    /// Remove a provider's stored credential.
    Logout { provider: String },
    /// Store an API key for a provider (read from --from-env or stdin).
    SetKey {
        provider: String,
        #[arg(long)]
        from_env: Option<String>,
    },
}

// ---------------- event printing ----------------

struct PrintEvents {
    streamed: bool,
}

impl EventSink for PrintEvents {
    fn text_delta(&mut self, s: &str) {
        print!("{s}");
        let _ = std::io::stdout().flush();
        self.streamed = true;
    }
    fn tool_call(&mut self, name: &str, input: &serde_json::Value) {
        eprintln!("\n[tool] {name} {}", compact_json(input));
    }
    fn tool_result(&mut self, name: &str, is_error: bool) {
        eprintln!("[tool] {name} -> {}", if is_error { "error" } else { "ok" });
    }
    fn notice(&mut self, s: &str) {
        eprintln!("[oah] {s}");
    }
}

fn compact_json(v: &serde_json::Value) -> String {
    let s = v.to_string();
    if s.chars().count() > 120 {
        format!("{}…", s.chars().take(120).collect::<String>())
    } else {
        s
    }
}

// ---------------- approval gates ----------------

struct PromptGate;

impl ApprovalGate for PromptGate {
    fn approve(&self, action: &str) -> Approval {
        eprint!("\nHuman-only action requested: {action}\nAllow it this once? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        match lock.read_line(&mut line) {
            Ok(_) => {
                let a = line.trim().to_ascii_lowercase();
                if a == "y" || a == "yes" {
                    Approval::Allow
                } else {
                    Approval::Deny
                }
            }
            Err(_) => Approval::Deny,
        }
    }
}

// ---------------- shared setup ----------------

struct Setup {
    provider: Arc<dyn Provider>,
    provider_id: String,
    model: String,
    registry: Arc<ToolRegistry>,
    agent_config: AgentConfig,
    critic: Option<CriticConfig>,
}

async fn setup(args: &RunArgs, interactive: bool) -> Result<Setup> {
    let cfg = open_agent_harness::config::load()?;
    let provider_id = args
        .provider
        .clone()
        .or_else(|| cfg.provider.clone())
        .unwrap_or_else(|| "anthropic".to_string());
    let model = args
        .model
        .clone()
        .or_else(|| cfg.model.clone())
        .or_else(|| {
            spec::spec(&provider_id)
                .and_then(|s| s.models.first().map(|m| m.to_string()))
        })
        .or_else(|| {
            if provider_id == "fake" {
                Some("fake-1".to_string())
            } else {
                None
            }
        })
        .ok_or_else(|| anyhow!("no model given and no default for provider {provider_id}"))?;

    let mut store = CredentialStore::load()?;
    let gate: Arc<dyn ApprovalGate> = if args.approve_all {
        Arc::new(AllowGate)
    } else if interactive || args.ask {
        Arc::new(PromptGate)
    } else {
        Arc::new(DenyGate)
    };
    let mut registry = ToolRegistry::new(gate);
    registry.human_only = cfg.human_only_list();

    let mut provider_config = ProviderConfig::new();
    provider_config.base_url = args.base_url.clone().or_else(|| cfg.base_url.clone());
    if provider_id == "azure" {
        if let Some(az) = &cfg.azure {
            provider_config.base_url = provider_config
                .base_url
                .or_else(|| az.endpoint.clone());
            provider_config.azure_deployment = az.deployment.clone();
            if let Some(v) = &az.api_version {
                provider_config.azure_api_version = v.clone();
            }
        }
    }
    // Codex OAuth needs the account id header when we have it.
    if provider_id == "openai-codex" {
        if let Some(StoredCredential::OAuth {
            account_id: Some(acc),
            ..
        }) = store.get("openai-codex")
        {
            provider_config
                .extra_headers
                .push(("chatgpt-account-id".to_string(), acc.clone()));
        }
    }

    let provider: Arc<dyn Provider> = if provider_id == "fake" {
        let script_path = args
            .script
            .clone()
            .ok_or_else(|| anyhow!("--provider fake requires --script <file.json>"))?;
        let text = std::fs::read_to_string(&script_path)
            .with_context(|| format!("reading script {}", script_path.display()))?;
        Arc::new(FakeProvider::from_json(&text)?)
    } else {
        let mut resolver = Resolver::new(std::mem::take(&mut store));
        let resolved = resolver
            .resolve(&provider_id, cfg.api_key.as_deref())
            .await?;
        store = resolver.store;
        if resolver.store_dirty {
            store.save()?;
        }
        Arc::from(build_provider(&provider_id, &provider_config, &resolved)?)
    };

    let mut agent_config = AgentConfig::default();
    cfg.apply_to(&mut agent_config);
    if let Some(v) = args.max_steps {
        agent_config.max_steps = v;
    }
    if let Some(v) = args.budget_tokens {
        agent_config.token_budget = Some(v);
    }
    if let Some(v) = args.budget_cost {
        agent_config.cost_budget_usd = Some(v);
    }
    if args.require_spec {
        agent_config.require_spec = true;
    }
    agent_config.stream = args.stream;
    // Spec: CLI --spec wins, then config spec_file.
    let spec_path = args.spec.clone().or_else(|| cfg.spec_file.as_ref().map(PathBuf::from));
    if let Some(path) = spec_path {
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading spec {}", path.display()))?;
        agent_config.spec = Some(text);
    }

    // Critic: build + enforce the cross-family invariant up front.
    let critic = if let Some(c) = &cfg.critic {
        validate_critic(
            &provider_id,
            &model,
            &c.provider,
            &c.model,
            c.allow_same_family,
        )?;
        let mut resolver = Resolver::new(store.clone());
        let resolved = resolver.resolve(&c.provider, None).await?;
        let cp = build_provider(&c.provider, &ProviderConfig::new(), &resolved)?;
        Some(CriticConfig {
            provider: Arc::from(cp),
            model: c.model.clone(),
            blocking: c.blocking,
        })
    } else {
        None
    };

    Ok(Setup {
        provider,
        provider_id,
        model,
        registry: Arc::new(registry),
        agent_config,
        critic,
    })
}

fn make_agent(setup: &Setup, args: &RunArgs) -> Agent {
    let mut agent = Agent::new(
        setup.provider.clone(),
        setup.model.clone(),
        setup.registry.clone(),
        setup.agent_config.clone(),
    );
    if let Some(cwd) = &args.cwd {
        agent.tool_ctx = ToolContext {
            cwd: cwd.clone(),
            bash_timeout_secs: 120,
        };
    }
    agent.critic = setup.critic.clone();
    agent
}

fn trace_path(args: &RunArgs) -> Result<PathBuf> {
    if let Some(p) = &args.trace_out {
        return Ok(p.clone());
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = dirs::data_dir()
        .ok_or_else(|| anyhow!("no data directory"))?
        .join("oah")
        .join("traces");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("trace-{ts}.json")))
}

fn print_outcome(outcome: &open_agent_harness::agent::RunOutcome, streamed: bool) {
    if !streamed && !outcome.final_text.is_empty() {
        println!("{}", outcome.final_text);
    }
    eprintln!(
        "\n[oah] stop: {} | steps: {} | tokens: {} in / {} out | cost: {} | compactions: {}",
        outcome.stop.as_str(),
        outcome.steps,
        outcome.usage.input_tokens,
        outcome.usage.output_tokens,
        outcome
            .cost_usd
            .map(|c| format!("${c:.4}"))
            .unwrap_or_else(|| "unknown".to_string()),
        outcome.compactions,
    );
    for w in &outcome.warnings {
        eprintln!("[oah] warning: {w}");
    }
    if let Some(review) = &outcome.critic_review {
        eprintln!("[oah] critic review:\n{review}");
    }
}

// ---------------- commands ----------------

async fn cmd_run(args: RunArgs, interactive: bool) -> Result<i32> {
    let setup = setup(&args, interactive).await?;
    let agent = make_agent(&setup, &args);
    let session_path = match args.session.clone().or_else(|| args.resume.clone()) {
        Some(p) => p,
        None => session::default_session_path()?,
    };
    let mut writer = SessionWriter::create(&session_path)?;
    let mut messages = Vec::new();
    if let Some(resume) = &args.resume {
        messages = session::load_messages(resume)?;
        eprintln!("[oah] resumed {} messages from {}", messages.len(), resume.display());
    }
    if interactive {
        // chat REPL
        eprintln!(
            "[oah] chat with {} / {} — type /exit to quit. Session: {}",
            setup.provider_id,
            setup.model,
            session_path.display()
        );
        let stdin = std::io::stdin();
        let mut lines = stdin.lock().lines();
        if let Some(first) = &args.task {
            messages.push(Message::user_text(first.clone()));
            let mut events = PrintEvents { streamed: false };
            let outcome = agent
                .run("chat", messages.clone(), Some(&mut writer), &mut events)
                .await?;
            print_outcome(&outcome, events.streamed);
            messages = outcome.messages.clone();
        }
        loop {
            eprint!("\n> ");
            let _ = std::io::stderr().flush();
            let line = match lines.next() {
                Some(Ok(l)) => l,
                _ => break,
            };
            let line = line.trim().to_string();
            if line.is_empty() {
                continue;
            }
            if line == "/exit" || line == "/quit" {
                break;
            }
            messages.push(Message::user_text(line));
            let mut events = PrintEvents { streamed: false };
            match agent
                .run("chat", messages.clone(), Some(&mut writer), &mut events)
                .await
            {
                Ok(outcome) => {
                    print_outcome(&outcome, events.streamed);
                    messages = outcome.messages.clone();
                }
                Err(e) => eprintln!("[oah] error: {e}"),
            }
        }
        return Ok(0);
    }
    let task = args
        .task
        .clone()
        .ok_or_else(|| anyhow!("`oah run` needs a task: oah run \"your task\""))?;
    messages.push(Message::user_text(task.clone()));
    let mut events = PrintEvents { streamed: false };
    let outcome = agent
        .run(&task, messages, Some(&mut writer), &mut events)
        .await?;
    let tp = trace_path(&args)?;
    std::fs::write(&tp, outcome.trace.to_json())?;
    print_outcome(&outcome, events.streamed);
    eprintln!("[oah] session: {}", session_path.display());
    eprintln!("[oah] trace (OpenAgentEval format): {}", tp.display());
    Ok(match outcome.stop {
        open_agent_harness::agent::AgentStop::Completed => 0,
        _ => 2,
    })
}

fn static_source(provider: &str, store: &CredentialStore) -> Source {
    let spec = spec::spec(provider);
    if let Some(s) = spec {
        for env_name in s.api_key_envs {
            if std::env::var(env_name).map(|v| !v.is_empty()).unwrap_or(false) {
                return Source::Env(env_name.to_string());
            }
        }
    }
    if store.get(provider).is_some() {
        return Source::Store;
    }
    match provider {
        "bedrock" => {
            if std::env::var("AWS_ACCESS_KEY_ID").is_ok()
                || dirs::home_dir().map(|h| h.join(".aws/credentials").exists()).unwrap_or(false)
            {
                return Source::AwsChain;
            }
        }
        "azure" => {
            if std::env::var("AZURE_CLIENT_ID").is_ok() {
                return Source::AzureEntra;
            }
        }
        "gemini" => {
            if open_agent_harness::cloud::adc_exists() {
                return Source::GoogleAdc;
            }
        }
        "ollama" => return Source::None,
        _ => {}
    }
    Source::None
}

async fn cmd_auth(action: AuthAction) -> Result<()> {
    match action {
        AuthAction::Status { provider } => {
            let store = CredentialStore::load()?;
            let ids: Vec<String> = match &provider {
                Some(p) => vec![p.clone()],
                None => spec::PROVIDERS.iter().map(|s| s.id.to_string()).collect(),
            };
            for id in ids {
                let src = static_source(&id, &store);
                let label = if src == Source::None && id != "ollama" {
                    "not configured"
                } else {
                    "ready"
                };
                println!("{id:<18} {label:<15} via {src}");
            }
            Ok(())
        }
        AuthAction::List => {
            let store = CredentialStore::load()?;
            if store.providers.is_empty() {
                println!("no stored credentials (env vars and cloud chains still apply)");
            }
            for (id, cred) in &store.providers {
                let kind = match cred {
                    StoredCredential::ApiKey { .. } => "api key",
                    StoredCredential::OAuth { .. } => "oauth",
                    StoredCredential::Aws { .. } => "aws keys",
                };
                println!("{id:<18} {kind}");
            }
            Ok(())
        }
        AuthAction::Logout { provider } => {
            let mut store = CredentialStore::load()?;
            if store.remove(&provider) {
                store.save()?;
                println!("removed stored credential for {provider}");
            } else {
                println!("no stored credential for {provider}");
            }
            Ok(())
        }
        AuthAction::SetKey { provider, from_env } => {
            let key = if let Some(var) = from_env {
                std::env::var(&var).with_context(|| format!("env var {var} is not set"))?
            } else {
                eprint!("Paste the API key for {provider} (input is not echoed to any log; it may be visible on your terminal): ");
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                line.trim().to_string()
            };
            if key.is_empty() {
                return Err(anyhow!("empty key"));
            }
            let mut store = CredentialStore::load()?;
            store.set(&provider, StoredCredential::ApiKey { key });
            store.save()?;
            println!("stored API key for {provider} in {}", auth::store_path()?.display());
            Ok(())
        }
        AuthAction::Login { provider, code } => cmd_login(&provider, code).await,
    }
}

async fn cmd_login(provider: &str, code_arg: Option<String>) -> Result<()> {
    // Google uses the user's own OAuth client.
    let oauth = if provider == "gemini" || provider == "google" {
        let cid = std::env::var("OAH_GOOGLE_CLIENT_ID").map_err(|_| {
            anyhow!(
                "Google OAuth needs your own OAuth client: set OAH_GOOGLE_CLIENT_ID and OAH_GOOGLE_CLIENT_SECRET (create a Desktop app client in Google Cloud Console), or use an API key / ADC instead (see docs/AUTH.md)"
            )
        })?;
        let secret = std::env::var("OAH_GOOGLE_CLIENT_SECRET")?;
        Some(auth::google_oauth_config(cid, secret))
    } else {
        auth::oauth_config(provider)
    };
    let cfg = match oauth {
        Some(c) => c,
        None => {
            // API-key providers: login == set-key.
            println!("{provider} uses an API key, not OAuth.");
            return Box::pin(cmd_auth(AuthAction::SetKey {
                provider: provider.to_string(),
                from_env: None,
            }))
            .await;
        }
    };
    let (verifier, challenge) = auth::pkce_pair();
    let state = uuid::Uuid::new_v4().simple().to_string();
    let url = auth::build_authorize_url(&cfg, &challenge, &state);
    println!("Open this URL in your browser and approve access:\n\n{url}\n");
    let code = if let Some(c) = code_arg {
        c
    } else {
        eprint!("Paste the authorization code (or the full redirect URL) here: ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        extract_code(line.trim())
    };
    if code.is_empty() {
        return Err(anyhow!("no code provided"));
    }
    let client = reqwest::Client::new();
    let tokens = auth::exchange_code(&client, &cfg, &code, &verifier).await?;
    let mut stored = tokens.clone().into_stored();
    // Codex: pull the account id out of the id_token claims if present.
    if let (Some(id_token), StoredCredential::OAuth { account_id, .. }) =
        (&tokens.id_token, &mut stored)
    {
        if let Some(acc) = account_id_from_id_token(id_token) {
            *account_id = Some(acc);
        }
    }
    let store_provider = if provider == "google" { "gemini" } else { provider };
    let mut store = CredentialStore::load()?;
    store.set(store_provider, stored);
    store.save()?;
    println!(
        "logged in: stored OAuth tokens for {store_provider} in {}",
        auth::store_path()?.display()
    );
    Ok(())
}

/// Extract the code from a pasted code, a full redirect URL, or the
/// `code#state` form Anthropic's callback page shows.
fn extract_code(pasted: &str) -> String {
    if let Some(idx) = pasted.find("code=") {
        let rest = &pasted[idx + 5..];
        let end = rest.find(|c| c == '&' || c == '#' || c == ' ' || c == '\n').unwrap_or(rest.len());
        return rest[..end].to_string();
    }
    if let Some(idx) = pasted.find('#') {
        return pasted[..idx].to_string();
    }
    pasted.to_string()
}

fn account_id_from_id_token(id_token: &str) -> Option<String> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let payload = URL_SAFE_NO_PAD.decode(parts[1]).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&payload).ok()?;
    v.get("https://api.openai.com/auth")
        .and_then(|a| a.get("chatgpt_account_id"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_string())
}

fn cmd_doctor() -> Result<()> {
    println!("oah {}", env!("CARGO_PKG_VERSION"));
    let cfg = open_agent_harness::config::load()?;
    match &cfg.loaded_from {
        Some(p) => println!("config: {}", p.display()),
        None => println!("config: none found (using defaults)"),
    }
    match auth::store_path() {
        Ok(p) => println!(
            "credential store: {} ({})",
            p.display(),
            if p.exists() { "exists" } else { "not created yet" }
        ),
        Err(e) => println!("credential store: error: {e}"),
    }
    match std::process::Command::new("git").arg("--version").output() {
        Ok(out) => println!("git: {}", String::from_utf8_lossy(&out.stdout).trim()),
        Err(_) => println!("git: NOT FOUND (needed for the revert test)"),
    }
    let store = CredentialStore::load()?;
    let ready = spec::PROVIDERS
        .iter()
        .filter(|s| static_source(s.id, &store) != Source::None || s.id == "ollama")
        .count();
    println!("providers with a credential source: {ready} of {}", spec::PROVIDERS.len());
    println!("run `oah auth status` for the per-provider breakdown");
    Ok(())
}

fn cmd_models(provider: Option<String>) -> Result<()> {
    let store = CredentialStore::load()?;
    for s in spec::PROVIDERS {
        if let Some(p) = &provider {
            if s.id != p {
                continue;
            }
        }
        let src = static_source(s.id, &store);
        println!(
            "{:<18} {:<28} family: {:<10} auth: {}",
            s.id,
            s.display,
            s.family,
            if s.id == "ollama" {
                "not required".to_string()
            } else if src == Source::None {
                "not configured".to_string()
            } else {
                format!("via {src}")
            }
        );
        for m in s.models {
            let price = open_agent_harness::pricing::price_for(s.id, m);
            let price_s = match price {
                Some(p) => format!("${}/{} per 1M in/out", p.input_per_m, p.output_per_m),
                None => "price unknown".to_string(),
            };
            println!("    - {m}  ({price_s})");
        }
        if s.oauth {
            println!("    OAuth login available: oah auth login {}", s.id);
        }
    }
    Ok(())
}

fn cmd_verify(revert_test: bool, cwd: Option<PathBuf>) -> Result<i32> {
    let cfg = open_agent_harness::config::load()?;
    let cwd = cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    if cfg.checks.is_empty() {
        println!(
            "no checks configured. Add [[checks]] entries to oah.toml, e.g.\n\n[[checks]]\nname = \"tests\"\ncommand = \"cargo test\"\nmin_checked = 1"
        );
        return Ok(1);
    }
    if revert_test {
        let report = open_agent_harness::verify::revert_test(&cfg.checks, &cwd)?;
        println!("revert test (method: {})", report.method);
        println!("baseline: {}", if report.baseline_passed { "pass" } else { "FAIL" });
        for r in &report.baseline {
            println!("  [{}] {} — {}", if r.passed { "pass" } else { "FAIL" }, r.name, r.reason);
        }
        println!("reverted tree: {}", if report.reverted_any_failed { "at least one check failed (good)" } else { "all checks passed (bad)" });
        for r in &report.reverted {
            println!("  [{}] {} — {}", if r.passed { "pass" } else { "fail" }, r.name, r.reason);
        }
        for n in &report.notes {
            println!("note: {n}");
        }
        println!("revert test: {}", if report.passed { "PASS" } else { "FAIL" });
        return Ok(if report.passed { 0 } else { 1 });
    }
    let report = open_agent_harness::verify::verify(&cfg.checks, &cwd)?;
    println!("canary self-test: ok (the machinery correctly fails bad checks)");
    for r in &report.results {
        println!(
            "[{}] {} — {}",
            if r.passed { "pass" } else { "FAIL" },
            r.name,
            r.reason
        );
    }
    println!("verify: {}", if report.passed { "PASS" } else { "FAIL" });
    Ok(if report.passed { 0 } else { 1 })
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let result: Result<i32> = match cli.command {
        Command::Run(args) => cmd_run(args, false).await,
        Command::Chat(args) => cmd_run(args, true).await,
        Command::Auth { action } => cmd_auth(action).await.map(|_| 0),
        Command::Doctor => cmd_doctor().map(|_| 0),
        Command::Verify { revert_test, cwd } => cmd_verify(revert_test, cwd),
        Command::Models { provider } => cmd_models(provider).map(|_| 0),
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    }
}
