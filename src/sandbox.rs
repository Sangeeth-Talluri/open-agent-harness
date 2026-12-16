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
//! Saved credential locations under `$HOME` (`.ssh`, `.aws`,
//! `.gnupg`, cloud and tool login directories, `.netrc`, and
//! friends — see [`CREDENTIAL_DIRS`] / [`CREDENTIAL_FILES`]) are
//! hidden from sandboxed commands by default: a command that
//! only needs the workspace has no business reading the user's
//! saved logins, and a compromised or prompt-injected command
//! should not be able to exfiltrate them. The one exception is
//! an explicitly chosen workspace: a credential location that
//! contains the working directory or a configured writable root
//! is left alone, because the user pointed the sandbox there on
//! purpose. `[sandbox] credentials = "visible"` opts out.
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

/// Whether saved credential locations under `$HOME` are visible
/// to sandboxed shell commands. Hidden is the default; visible
/// is an explicit opt-out for workflows that genuinely need a
/// saved login inside the sandbox (e.g. a deploy command).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CredentialVisibility {
    #[default]
    Hidden,
    Visible,
}

impl CredentialVisibility {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "hidden" => Ok(CredentialVisibility::Hidden),
            "visible" => Ok(CredentialVisibility::Visible),
            other => anyhow::bail!(
                "unknown sandbox credentials value '{other}' (expected 'hidden' or 'visible')"
            ),
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            CredentialVisibility::Hidden => "hidden",
            CredentialVisibility::Visible => "visible",
        }
    }
}

/// Credential directories under `$HOME`, hidden by default in
/// workspace mode. Relative paths, joined onto the home dir.
pub const CREDENTIAL_DIRS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".azure",
    ".kube",
    ".docker",
    ".config/gh",
    ".config/gcloud",
];

/// Credential files under `$HOME`, hidden by default in
/// workspace mode. Relative paths, joined onto the home dir.
pub const CREDENTIAL_FILES: &[&str] = &[".netrc", ".git-credentials"];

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
    /// Whether saved credential locations under `$HOME` are
    /// hidden from sandboxed commands. Default: hidden.
    pub credentials: CredentialVisibility,
    /// The home directory credential locations are resolved
    /// under. Carried explicitly (not read from the environment
    /// at wrap time) so the policy is fixed at setup and tests
    /// can point it at a fake home.
    home_dir: Option<PathBuf>,
    backend: Option<Backend>,
}

impl SandboxPolicy {
    pub fn off() -> Self {
        SandboxPolicy {
            mode: SandboxMode::Off,
            network: false,
            writable_roots: Vec::new(),
            credentials: CredentialVisibility::Hidden,
            home_dir: None,
            backend: None,
        }
    }

    /// Workspace mode with the platform backend detected now, so
    /// a missing backend is known at setup time, not mid-run.
    pub fn workspace(
        network: bool,
        writable_roots: Vec<PathBuf>,
        credentials: CredentialVisibility,
    ) -> Self {
        SandboxPolicy {
            mode: SandboxMode::Workspace,
            network,
            writable_roots,
            credentials,
            home_dir: dirs::home_dir(),
            backend: detect_backend(),
        }
    }

    /// Build from parts with an explicit backend and home dir
    /// (tests).
    #[cfg(test)]
    fn with_backend(
        mode: SandboxMode,
        network: bool,
        writable_roots: Vec<PathBuf>,
        credentials: CredentialVisibility,
        home_dir: Option<PathBuf>,
        backend: Option<Backend>,
    ) -> Self {
        SandboxPolicy {
            mode,
            network,
            writable_roots,
            credentials,
            home_dir,
            backend,
        }
    }

    /// The credential locations to hide for a command whose
    /// explicitly-chosen writable places are `explicit_roots`
    /// (the working directory plus configured writable roots,
    /// already absolutized by the caller). Each entry is the
    /// path and whether it is a directory. Empty when the user
    /// opted into visible credentials or no home dir is known.
    ///
    /// A location that *contains* an explicit root is skipped:
    /// the user pointed the workspace inside it on purpose, and
    /// hiding it would hide their own workspace. A location
    /// merely *inside* an explicit root is still hidden — the
    /// overlay/deny is applied after the workspace grant, so it
    /// wins for that subtree only.
    fn credential_locations_to_hide(&self, explicit_roots: &[PathBuf]) -> Vec<(PathBuf, bool)> {
        if self.credentials == CredentialVisibility::Visible {
            return Vec::new();
        }
        let Some(home) = &self.home_dir else {
            return Vec::new();
        };
        // Canonicalize where possible so a home or workspace
        // spelled through a symlink still compares equal to the
        // real path (Seatbelt matches canonical paths; bubblewrap
        // mounts over the real directory either way).
        let canonical = |p: &Path| {
            let abs = crate::checkpoints::normalize_lexical(&absolutize(p));
            std::fs::canonicalize(&abs).unwrap_or(abs)
        };
        let home = canonical(home);
        let explicit_roots: Vec<PathBuf> =
            explicit_roots.iter().map(|r| canonical(r)).collect();
        let mut out = Vec::new();
        for (rel, is_dir) in CREDENTIAL_DIRS
            .iter()
            .map(|d| (*d, true))
            .chain(CREDENTIAL_FILES.iter().map(|f| (*f, false)))
        {
            let path = home.join(rel);
            if explicit_roots.iter().any(|r| r == &path || r.starts_with(&path)) {
                continue;
            }
            out.push((path, is_dir));
        }
        out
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
                    "sandbox: workspace ({}, network {}, credentials {})",
                    b.name(),
                    if self.network { "allowed" } else { "off" },
                    self.credentials.as_str()
                ),
                None => "sandbox: workspace requested but NO backend available — shell commands will be refused".to_string(),
            },
        }
    }

    /// The scope a human is approving when a shell command is
    /// gated: mode, what stays writable, network, and whether
    /// saved credential locations are visible. Fuller than
    /// [`Self::describe`] (the setup banner), because an
    /// approval decision needs the consequences, not the label.
    pub fn approval_description(&self) -> String {
        match self.mode {
            SandboxMode::Off => "off — no OS sandbox: shell commands run with your permissions, network unrestricted, saved credential locations visible"
                .to_string(),
            SandboxMode::Workspace => {
                let network = if self.network { "allowed" } else { "off" };
                let credentials = self.credentials.as_str();
                match &self.backend {
                    Some(b) => {
                        let mut writable =
                            "the working directory and /tmp".to_string();
                        if !self.writable_roots.is_empty() {
                            let roots: Vec<String> = self
                                .writable_roots
                                .iter()
                                .map(|r| r.display().to_string())
                                .collect();
                            writable.push_str(&format!(
                                ", plus extra writable roots [{}]",
                                roots.join(", ")
                            ));
                        }
                        format!(
                            "workspace ({}): writes limited to {writable}, the rest read-only; network {network}; saved credential locations {credentials}",
                            b.name()
                        )
                    }
                    None => format!(
                        "workspace requested but NO backend available — shell commands will be refused, never run unsandboxed (network would be {network}; saved credential locations {credentials})"
                    ),
                }
            }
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
                let mut explicit_roots = vec![cwd_abs.clone()];
                for root in &self.writable_roots {
                    let r = crate::checkpoints::normalize_lexical(&absolutize(root));
                    explicit_roots.push(r.clone());
                    if r != cwd_abs && r.exists() {
                        out.push("--bind".into());
                        out.push(r.to_string_lossy().to_string());
                        out.push(r.to_string_lossy().to_string());
                    }
                }
                // Hide saved credential locations. These overlays
                // come after every bind above — later mounts win,
                // so they cover the read-only root bind and any
                // workspace bind that happens to contain them.
                // Only paths that exist are overlaid: bubblewrap
                // cannot create a mount point inside the read-only
                // root bind, and a location that does not exist
                // holds no credentials to read. Directories get
                // an empty tmpfs; files get /dev/null bound over
                // them, so they read as empty.
                for (path, _is_dir) in self.credential_locations_to_hide(&explicit_roots) {
                    // Overlay by what is actually there, not by
                    // what the location usually is.
                    if path.is_dir() {
                        out.push("--tmpfs".into());
                        out.push(path.to_string_lossy().to_string());
                    } else if path.is_file() {
                        out.push("--ro-bind".into());
                        out.push("/dev/null".into());
                        out.push(path.to_string_lossy().to_string());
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
                let mut explicit_roots = vec![cwd_c.clone()];
                explicit_roots.extend(roots_c.iter().cloned());
                // Unlike bubblewrap, Seatbelt deny rules cost
                // nothing for paths that do not exist yet, so
                // every credential location is denied, existing
                // or not.
                let hidden = self.credential_locations_to_hide(&explicit_roots);
                let profile = seatbelt_profile(&cwd_c, &roots_c, self.network, &hidden);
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
/// only when enabled. `hidden_credentials` (path + is-directory)
/// are denied read and write after the general allows — in
/// Seatbelt the later matching rule wins, so these carve the
/// credential locations back out of the broad read allow and
/// out of any writable root that contains them. Paths are
/// escaped for the profile language.
pub fn seatbelt_profile(
    cwd: &Path,
    extra_roots: &[PathBuf],
    network: bool,
    hidden_credentials: &[(PathBuf, bool)],
) -> String {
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
    let mut profile = format!(
        "(version 1)\n(deny default)\n(allow process-exec)\n(allow process-fork)\n(allow signal (target self))\n(allow sysctl-read)\n(allow mach-lookup)\n(allow file-read*)\n(allow file-write* {})\n{}\n",
        writes.join(" "),
        network_rule
    );
    if !hidden_credentials.is_empty() {
        let filters: Vec<String> = hidden_credentials
            .iter()
            .map(|(p, is_dir)| {
                if *is_dir {
                    format!("(subpath \"{}\")", esc(p))
                } else {
                    format!("(literal \"{}\")", esc(p))
                }
            })
            .collect();
        profile.push_str(&format!(
            "(deny file-read* {})\n(deny file-write* {})\n",
            filters.join(" "),
            filters.join(" ")
        ));
    }
    profile
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bwrap_policy(network: bool) -> SandboxPolicy {
        SandboxPolicy::with_backend(
            SandboxMode::Workspace,
            network,
            Vec::new(),
            CredentialVisibility::Hidden,
            None,
            Some(Backend::Bubblewrap(PathBuf::from("/usr/bin/bwrap"))),
        )
    }

    /// A fake home with some credential locations present
    /// (.ssh, .aws, .config/gh dirs; .netrc file) and the rest
    /// absent. Canonicalized so path assertions hold on
    /// platforms where the temp dir is a symlink.
    fn fake_home() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("oah-sbx-home-{}", uuid::Uuid::new_v4()));
        for rel in [".ssh", ".aws", ".config/gh"] {
            std::fs::create_dir_all(dir.join(rel)).unwrap();
        }
        std::fs::write(dir.join(".netrc"), "machine example").unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    fn bwrap_policy_home(
        credentials: CredentialVisibility,
        home: &Path,
        writable_roots: Vec<PathBuf>,
    ) -> SandboxPolicy {
        SandboxPolicy::with_backend(
            SandboxMode::Workspace,
            false,
            writable_roots,
            credentials,
            Some(home.to_path_buf()),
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
        let p = SandboxPolicy::with_backend(
            SandboxMode::Workspace,
            false,
            Vec::new(),
            CredentialVisibility::Hidden,
            None,
            None,
        );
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
        let profile = seatbelt_profile(Path::new("/work/proj"), &[], false, &[]);
        assert!(profile.contains("(subpath \"/work/proj\")"));
        assert!(profile.contains("(deny network*)"));
        assert!(profile.contains("(allow file-read*)"));
        let profile_net = seatbelt_profile(Path::new("/work/proj"), &[], true, &[]);
        assert!(profile_net.contains("(allow network*)"));
    }

    #[test]
    fn seatbelt_profile_escapes_quotes_in_paths() {
        // A path containing a quote must not break out of the
        // profile's string and rewrite the policy.
        let profile = seatbelt_profile(Path::new("/work/evil\") (allow file-write* (subpath \"/etc"), &[], false, &[]);
        assert!(!profile.contains("(subpath \"/etc\")"), "{profile}");
        assert!(profile.contains("\\\""));
    }

    #[test]
    fn bwrap_hides_existing_credential_locations_by_default() {
        let home = fake_home();
        let p = bwrap_policy_home(CredentialVisibility::Hidden, &home, Vec::new());
        let (_, args) = p.wrap(Path::new("/work/proj"), "true", &[]).unwrap();
        let joined = args.join(" ");
        let h = home.to_string_lossy();
        assert!(joined.contains(&format!("--tmpfs {h}/.ssh")), "{joined}");
        assert!(joined.contains(&format!("--tmpfs {h}/.aws")), "{joined}");
        assert!(joined.contains(&format!("--tmpfs {h}/.config/gh")), "{joined}");
        assert!(
            joined.contains(&format!("--ro-bind /dev/null {h}/.netrc")),
            "{joined}"
        );
        // Locations that do not exist are not overlaid (bubblewrap
        // cannot create the mount point inside the read-only root).
        assert!(!joined.contains(".gnupg"), "{joined}");
        assert!(!joined.contains(".git-credentials"), "{joined}");
        // Overlays come after the workspace bind: later mounts win.
        let bind_at = joined.find("--bind /work/proj").unwrap();
        let tmpfs_at = joined.find("--tmpfs").unwrap();
        assert!(tmpfs_at > bind_at, "{joined}");
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn bwrap_visible_credentials_opt_out_hides_nothing() {
        let home = fake_home();
        let p = bwrap_policy_home(CredentialVisibility::Visible, &home, Vec::new());
        let (_, args) = p.wrap(Path::new("/work/proj"), "true", &[]).unwrap();
        let joined = args.join(" ");
        assert!(!joined.contains("--tmpfs"), "{joined}");
        assert!(!joined.contains("/dev/null"), "{joined}");
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn bwrap_workspace_inside_a_credential_dir_is_not_hidden() {
        // The user pointed the workspace inside ~/.ssh on purpose:
        // hiding it would hide their own workspace. Other
        // credential locations stay hidden.
        let home = fake_home();
        let cwd = home.join(".ssh").join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        let p = bwrap_policy_home(CredentialVisibility::Hidden, &home, Vec::new());
        let (_, args) = p.wrap(&cwd, "true", &[]).unwrap();
        let joined = args.join(" ");
        let h = home.to_string_lossy();
        assert!(!joined.contains(&format!("--tmpfs {h}/.ssh")), "{joined}");
        assert!(joined.contains(&format!("--tmpfs {h}/.aws")), "{joined}");
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn bwrap_writable_root_inside_a_credential_dir_is_not_hidden() {
        let home = fake_home();
        let root = home.join(".aws").join("cache");
        std::fs::create_dir_all(&root).unwrap();
        let p = bwrap_policy_home(CredentialVisibility::Hidden, &home, vec![root]);
        let (_, args) = p.wrap(Path::new("/work/proj"), "true", &[]).unwrap();
        let joined = args.join(" ");
        let h = home.to_string_lossy();
        assert!(!joined.contains(&format!("--tmpfs {h}/.aws")), "{joined}");
        assert!(joined.contains(&format!("--tmpfs {h}/.ssh")), "{joined}");
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn seatbelt_profile_denies_credential_locations_after_allows() {
        let hidden = vec![
            (PathBuf::from("/home/u/.ssh"), true),
            (PathBuf::from("/home/u/.config/gcloud"), true),
            (PathBuf::from("/home/u/.netrc"), false),
        ];
        let profile = seatbelt_profile(Path::new("/work/proj"), &[], false, &hidden);
        assert!(
            profile.contains("(deny file-read* (subpath \"/home/u/.ssh\")"),
            "{profile}"
        );
        assert!(profile.contains("(subpath \"/home/u/.config/gcloud\")"), "{profile}");
        assert!(profile.contains("(literal \"/home/u/.netrc\")"), "{profile}");
        assert!(profile.contains("(deny file-write*"), "{profile}");
        // Denies must follow the broad allows: later rule wins.
        let allow_at = profile.find("(allow file-read*)").unwrap();
        let deny_at = profile.find("(deny file-read*").unwrap();
        assert!(deny_at > allow_at, "{profile}");
    }

    #[test]
    fn credential_visibility_parses_and_rejects_unknown() {
        assert_eq!(
            CredentialVisibility::parse("hidden").unwrap(),
            CredentialVisibility::Hidden
        );
        assert_eq!(
            CredentialVisibility::parse(" Visible ").unwrap(),
            CredentialVisibility::Visible
        );
        let err = CredentialVisibility::parse("hidde").unwrap_err();
        assert!(err.to_string().contains("unknown sandbox credentials"), "{err}");
    }

    #[test]
    fn describe_states_credential_visibility() {
        let home = fake_home();
        let hidden = bwrap_policy_home(CredentialVisibility::Hidden, &home, Vec::new());
        assert!(hidden.describe().contains("credentials hidden"), "{}", hidden.describe());
        let visible = bwrap_policy_home(CredentialVisibility::Visible, &home, Vec::new());
        assert!(
            visible.describe().contains("credentials visible"),
            "{}",
            visible.describe()
        );
        std::fs::remove_dir_all(&home).ok();
    }
}
