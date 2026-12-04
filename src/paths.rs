//! Base-directory resolution, shared by every store (graph,
//! sessions, memory, lessons, traces, artifacts, auth).
//!
//! `dirs::data_dir()` / `dirs::config_dir()` follow each
//! platform's own convention: on Linux they honor
//! `XDG_DATA_HOME` / `XDG_CONFIG_HOME`; on macOS they ignore
//! those variables and always return
//! `~/Library/Application Support`. That split made oah's
//! stores land in different places depending on the OS —
//! and made XDG-based isolation (tests, sandboxed runs,
//! portable installs) silently not work on macOS.
//!
//! The rule here: when the XDG variable holds an *absolute*
//! path it wins on every platform (the XDG basedir spec
//! treats a relative value as invalid, so relative values
//! are ignored). When it is unset or invalid, the platform
//! default from `dirs` applies, unchanged — a user who never
//! sets XDG variables sees exactly the pre-fix locations.

use std::ffi::OsStr;
use std::path::PathBuf;

/// The XDG override if `value` is an absolute path, else the
/// platform fallback. Pure, so the rule is testable without
/// touching the process environment.
fn xdg_or(value: Option<&OsStr>, fallback: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(value) = value {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Some(path);
        }
    }
    fallback
}

/// The base data directory: `$XDG_DATA_HOME` (absolute) on
/// every platform, else `dirs::data_dir()`.
pub fn data_dir() -> Option<PathBuf> {
    xdg_or(std::env::var_os("XDG_DATA_HOME").as_deref(), dirs::data_dir())
}

/// The base config directory: `$XDG_CONFIG_HOME` (absolute)
/// on every platform, else `dirs::config_dir()`.
pub fn config_dir() -> Option<PathBuf> {
    xdg_or(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        dirs::config_dir(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn absolute_xdg_value_wins_over_the_fallback() {
        let xdg = OsString::from("/some/where/data");
        let fallback = Some(PathBuf::from("/platform/default"));
        assert_eq!(
            xdg_or(Some(&xdg), fallback),
            Some(PathBuf::from("/some/where/data"))
        );
    }

    #[test]
    fn relative_xdg_value_is_invalid_and_ignored() {
        // The XDG basedir spec: a relative value is invalid
        // and must be ignored, not resolved against the cwd.
        let xdg = OsString::from("relative/data");
        let fallback = Some(PathBuf::from("/platform/default"));
        assert_eq!(
            xdg_or(Some(&xdg), fallback.clone()),
            fallback
        );
    }

    #[test]
    fn unset_xdg_value_uses_the_fallback() {
        let fallback = Some(PathBuf::from("/platform/default"));
        assert_eq!(xdg_or(None, fallback.clone()), fallback);
        assert_eq!(xdg_or(None, None), None);
    }
}
