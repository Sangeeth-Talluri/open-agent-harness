//! OS-level sandboxing for shell commands.
//!
//! The human-only gate decides *whether* a command runs. The
//! sandbox decides *what it can touch if it does* — the two axes
//! are independent and compose: a gated command is still gated,
//! and a sandboxed command is still gated first.
//!
//! `mode = "workspace"` wraps every `bash` tool command in the
//! platform's OS sandbox:
//!
//! - **Linux**: bubblewrap — the whole filesystem read-only, the
//!   working directory (plus `/tmp` and any configured extra
//!   roots) writable, network namespace unshared unless network
//!   is explicitly enabled.
//! - **macOS**: `/usr/bin/sandbox-exec` with a generated Seatbelt
//!   profile — read everywhere, write only under the working
//!   directory, `/tmp`, and extra roots; network denied unless
//!   enabled. The binary path is hardcoded, never resolved via
//!   `PATH`, so a compromised `PATH` cannot substitute a fake.
//!
//! Fail-closed: when workspace mode is requested but no backend
//! is available on this platform, commands do NOT run bare — the
//! tool returns an error saying so. Silently dropping the sandbox
//! would be worse than not offering one.
//!
//! Honest limits: only the `bash` tool is wrapped. The harness's
//! own file tools run in-process (they are bounded by the gate,
//! the write-scope enforcement, and checkpoints instead), MCP
//! servers are separate processes the user configured, and user
//! hooks are the user's own commands. On Windows there is no
//! backend yet; workspace mode fails closed there.

use anyhow::Result;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    Off,
    Workspace,
}

impl SandboxMode {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(SandboxMode::Off),
            "workspace" => Ok(SandboxMode::Workspace),
            other => anyhow::bail!("unknown sandbox mode '{other}' (expected 'off' or 'workspace')"),
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            SandboxMode::Off => "off",
            SandboxMode::Workspace => "workspace",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Backend {
    // Each variant is constructed only on its own platform
    // (Bubblewrap on Linux, Seatbelt on macOS) — plus, for
    // Bubblewrap, in cross-platform tests. On every other
    // platform the variant is legitimately never constructed,
    // so the dead-code lint is silenced there only; on the
    // native platform the lint stays live.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Bubblewrap(PathBuf),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Seatbelt(PathBuf),
}

impl Backend {
    fn name(&self) -> &'static str {
        match self {
            Backend::Bubblewrap(_) => "bubblewrap",
            Backend::Seatbelt(_) => "seatbelt",
        }
    }
}

/// The sandbox policy carried by the tool context.
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    /// Allow network access inside the sandbox. Default false in
    /// workspace mode: commands run with no network namespace.
    pub network: bool,
    /// Extra writable roots beyond the working directory and
    /// `/tmp` (e.g. a build cache under `$HOME`).
    pub writable_roots: Vec<PathBuf>,
    backend: Option<Backend>,
}

impl SandboxPolicy {
    pub fn off() -> Self {
        SandboxPolicy {
            mode: SandboxMode::Off,
            network: false,
            writable_roots: Vec::new(),
            backend: None,
        }
    }

    /// Workspace mode with the platform backend detected now, so
    /// a missing backend is known at setup time, not mid-run.
    pub fn workspace(network: bool, writable_roots: Vec<PathBuf>) -> Self {
        SandboxPolicy {
            mode: SandboxMode::Workspace,
            network,
            writable_roots,
            backend: detect_backend(),
        }
    }

    /// Build from parts with an explicit backend (tests).
    #[cfg(test)]
    fn with_backend(
        mode: SandboxMode,
        network: bool,
        writable_roots: Vec<PathBuf>,
        backend: Option<Backend>,
    ) -> Self {
        SandboxPolicy {
            mode,
            network,
            writable_roots,
            backend,
        }
    }

    pub fn is_active(&self) -> bool {
        self.mode != SandboxMode::Off
    }

    pub fn backend_name(&self) -> Option<&'static str> {
        self.backend.as_ref().map(|b| b.name())
    }

    /// One-line description for setup banners and records.
    pub fn describe(&self) -> String {
        match self.mode {
            SandboxMode::Off => "sandbox: off".to_string(),
            SandboxMode::Workspace => match &self.backend {
                Some(b) => format!(
                    "sandbox: workspace ({}, network {})",
                    b.name(),
                    if self.network { "allowed" } else { "off" }
                ),
                None => "sandbox: workspace requested but NO backend available — shell commands will be refused".to_string(),
            },
        }
    }

    /// Wrap a program + argv in the sandbox. Returns the program
    /// and argv to actually execute. An error means: do not run
    /// the command at all (fail closed).
    pub fn wrap(&self, cwd: &Path, program: &str, args: &[String]) -> Result<(String, Vec<String>)> {
        if self.mode == SandboxMode::Off {
            return Ok((program.to_string(), args.to_vec()));
        }
        let backend = self.backend.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "sandbox mode 'workspace' was requested but no sandbox backend is available on this platform (Linux needs bubblewrap on PATH; macOS uses /usr/bin/sandbox-exec). The command was NOT run unsandboxed."
            )
        })?;
        let cwd_abs = crate::checkpoints::normalize_lexical(&absolutize(cwd));
        match backend {
            Backend::Bubblewrap(bwrap) => {
                let mut out: Vec<String> = vec![
                    "--ro-bind".into(),
                    "/".into(),
                    "/".into(),
                    "--dev".into(),
                    "/dev".into(),
                    "--proc".into(),
                    "/proc".into(),
                    "--bind".into(),
                    "/tmp".into(),
                    "/tmp".into(),
                    "--bind".into(),
                    cwd_abs.to_string_lossy().to_string(),
                    cwd_abs.to_string_lossy().to_string(),
                ];
                for root in &self.writable_roots {
                    let r = crate::checkpoints::normalize_lexical(&absolutize(root));
                    if r != cwd_abs && r.exists() {
                        out.push("--bind".into());
                        out.push(r.to_string_lossy().to_string());
                        out.push(r.to_string_lossy().to_string());
                    }
                }
                if !self.network {
                    out.push("--unshare-net".into());
                }
                out.push("--die-with-parent".into());
                out.push("--chdir".into());
                out.push(cwd_abs.to_string_lossy().to_string());
                out.push("--".into());
                out.push(program.to_string());
                out.extend(args.iter().cloned());
                Ok((bwrap.to_string_lossy().to_string(), out))
            }
            Backend::Seatbelt(exec) => {
                // Seatbelt matches canonical paths: a root spelled
                // through a symlink (/var -> /private/var, the
                // macOS temp-dir case) would silently fail to match
                // the real path and deny writes inside the
                // workspace itself. Canonicalize every root.
                let canonical = |p: &Path| {
                    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
                };
                let cwd_c = canonical(&cwd_abs);
                let roots_c: Vec<PathBuf> =
                    self.writable_roots.iter().map(|r| canonical(r)).collect();
                let profile = seatbelt_profile(&cwd_c, &roots_c, self.network);
                let mut out = vec![
                    "-p".to_string(),
                    profile,
                    "--".to_string(),
                    program.to_string(),
                ];
                out.extend(args.iter().cloned());
                Ok((exec.to_string_lossy().to_string(), out))
            }
        }
    }
}

fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    }
}

fn detect_backend() -> Option<Backend> {
    #[cfg(target_os = "macos")]
    {
        let exec = PathBuf::from("/usr/bin/sandbox-exec");
        if exec.exists() {
            return Some(Backend::Seatbelt(exec));
        }
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(path) = find_on_path("bwrap") {
            return Some(Backend::Bubblewrap(path));
        }
        return None;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// Resolve a binary on `PATH`. Only the Linux backend
/// detection needs this (macOS uses the hardcoded
/// `/usr/bin/sandbox-exec`), so it exists only on Linux.
#[cfg(target_os = "linux")]
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Generate the Seatbelt profile: read everywhere (builds need
/// the toolchain), write only under the writable roots, network
/// only when enabled. Paths are escaped for the profile language.
pub fn seatbelt_profile(cwd: &Path, extra_roots: &[PathBuf], network: bool) -> String {
    let esc = |p: &Path| {
        p.to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    };
    let mut writes = vec![
        format!("(subpath \"{}\")", esc(cwd)),
        "(subpath \"/tmp\")".to_string(),
        "(subpath \"/private/tmp\")".to_string(),
    ];
    for r in extra_roots {
        writes.push(format!("(subpath \"{}\")", esc(r)));
    }
    let network_rule = if network {
        "(allow network*)"
    } else {
        "(deny network*)"
    };
    format!(
        "(version 1)\n(deny default)\n(allow process-exec)\n(allow process-fork)\n(allow signal (target self))\n(allow sysctl-read)\n(allow mach-lookup)\n(allow file-read*)\n(allow file-write* {})\n{}\n",
        writes.join(" "),
        network_rule
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bwrap_policy(network: bool) -> SandboxPolicy {
        SandboxPolicy::with_backend(
            SandboxMode::Workspace,
            network,
            Vec::new(),
            Some(Backend::Bubblewrap(PathBuf::from("/usr/bin/bwrap"))),
        )
    }

    #[test]
    fn off_mode_is_a_passthrough() {
        let p = SandboxPolicy::off();
        let (prog, args) = p.wrap(Path::new("/tmp"), "echo", &["hi".to_string()]).unwrap();
        assert_eq!(prog, "echo");
        assert_eq!(args, vec!["hi".to_string()]);
    }

    #[test]
    fn workspace_without_backend_fails_closed() {
        // Adversarial: a policy that *claims* a sandbox but has no
        // backend must refuse, never fall back to running bare.
        let p = SandboxPolicy::with_backend(SandboxMode::Workspace, false, Vec::new(), None);
        let err = p.wrap(Path::new("/tmp"), "echo", &[]).unwrap_err();
        assert!(err.to_string().contains("NOT run unsandboxed"), "{err}");
    }

    #[test]
    fn bwrap_wrap_binds_workspace_writable_and_root_readonly() {
        let p = bwrap_policy(false);
        let (prog, args) = p
            .wrap(Path::new("/work/proj"), "bash", &["-c".into(), "ls".into()])
            .unwrap();
        assert_eq!(prog, "/usr/bin/bwrap");
        let joined = args.join(" ");
        assert!(joined.contains("--ro-bind / /"), "{joined}");
        assert!(joined.contains("--bind /work/proj /work/proj"), "{joined}");
        assert!(joined.contains("--unshare-net"), "network off by default: {joined}");
        assert!(joined.ends_with("-- bash -c ls"), "{joined}");
    }

    #[test]
    fn bwrap_network_allowed_omits_unshare() {
        let p = bwrap_policy(true);
        let (_, args) = p.wrap(Path::new("/work"), "true", &[]).unwrap();
        assert!(!args.iter().any(|a| a == "--unshare-net"));
    }

    #[test]
    fn seatbelt_profile_scopes_writes_and_network() {
        let profile = seatbelt_profile(Path::new("/work/proj"), &[], false);
        assert!(profile.contains("(subpath \"/work/proj\")"));
        assert!(profile.contains("(deny network*)"));
        assert!(profile.contains("(allow file-read*)"));
        let profile_net = seatbelt_profile(Path::new("/work/proj"), &[], true);
        assert!(profile_net.contains("(allow network*)"));
    }

    #[test]
    fn seatbelt_profile_escapes_quotes_in_paths() {
        // A path containing a quote must not break out of the
        // profile's string and rewrite the policy.
        let profile = seatbelt_profile(Path::new("/work/evil\") (allow file-write* (subpath \"/etc"), &[], false);
        assert!(!profile.contains("(subpath \"/etc\")"), "{profile}");
        assert!(profile.contains("\\\""));
    }
}
