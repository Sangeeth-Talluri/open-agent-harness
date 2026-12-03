//! The gate handoff wizard (from the skill review's small
//! items): when a loop or orchestrate run stops on a human-only
//! block and the remainder is a *procedure* — a sequence of
//! actions only a human can take — the run emits a staged bash
//! wizard the human can walk through, ending with the command
//! that resumes the run.
//!
//! The wizard comes from a FIXED template file
//! (`assets/wizard-template.sh`, embedded at build time). The
//! template is library code and is never model-edited: the run
//! fills in only two things — the stage list (the denied
//! human-only subjects, as instructions) and the resume command
//! (the run's own invocation). Generated wizards are statically
//! verified with `bash -n` before they are written; a wizard
//! that does not parse is never emitted.

use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};

/// The fixed wizard template (library code, never model-edited).
pub const TEMPLATE: &str = include_str!("../assets/wizard-template.sh");

/// Shell-quote one string for embedding in the generated script
/// (single quotes; embedded single quotes escaped the standard
/// way).
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Render a wizard from the fixed template: `stages` are the
/// human's instructions, one per stage; `resume_command` is
/// printed at the end.
pub fn render_wizard(stages: &[String], resume_command: &str) -> String {
    let mut stage_lines = String::new();
    for s in stages {
        stage_lines.push_str(&format!("  {}\n", shell_quote(s)));
    }
    TEMPLATE
        .replace("## STAGES ##", stage_lines.trim_end())
        .replace("## RESUME ##", resume_command)
}

/// Statically verify a generated wizard: `bash -n` must accept
/// it. A wizard that does not parse is never emitted.
pub fn verify_wizard(script: &str) -> Result<()> {
    let tmp = std::env::temp_dir().join(format!(
        "oah-wizard-check-{}.sh",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&tmp, script)?;
    let out = std::process::Command::new("bash")
        .arg("-n")
        .arg(&tmp)
        .output();
    let _ = std::fs::remove_file(&tmp);
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(anyhow!(
            "generated wizard fails bash -n: {}",
            String::from_utf8_lossy(&o.stderr)
        )),
        Err(e) => Err(anyhow!("could not run bash -n on the generated wizard: {e}")),
    }
}

/// Emit a handoff wizard for `blocks` (the denied human-only
/// subjects) into `dir` under `name`: render, verify, write,
/// make executable. Returns the wizard's path.
pub fn emit_handoff_wizard(
    blocks: &[String],
    resume_command: &str,
    dir: &Path,
    name: &str,
) -> Result<PathBuf> {
    if blocks.is_empty() {
        return Err(anyhow!("no human-only blocks — no wizard to emit"));
    }
    let stages: Vec<String> = blocks
        .iter()
        .map(|b| format!("Do the human-only action the run was denied: {b}"))
        .collect();
    let script = render_wizard(&stages, resume_command);
    verify_wizard(&script)?;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    std::fs::write(&path, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
    }
    Ok(path)
}

/// Reconstruct this process's invocation as a resume command
/// (argv[1..], shell-quoted, behind the literal `oah`).
pub fn resume_command() -> String {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = String::from("oah");
    for a in &args {
        out.push(' ');
        out.push_str(&shell_quote(a));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_wizard_parses_and_carries_stages() {
        let stages = vec![
            "Do the human-only action the run was denied: bash: git push origin main".to_string(),
            "Approve the deployment in the dashboard (it's 'prod')".to_string(),
        ];
        let script = render_wizard(&stages, "oah loop 'fix it' --check 'cargo test'");
        assert!(script.contains("git push origin main"));
        assert!(script.contains("oah loop 'fix it' --check 'cargo test'"));
        assert!(!script.contains("## STAGES ##"));
        assert!(!script.contains("## RESUME ##"));
        verify_wizard(&script).unwrap();
    }

    #[test]
    fn emit_writes_an_executable_verified_wizard() {
        let dir = std::env::temp_dir().join(format!("oah-wizard-{}", uuid::Uuid::new_v4()));
        let path = emit_handoff_wizard(
            &["bash: git push origin main".to_string()],
            "oah orchestrate 'task'",
            &dir,
            "oah-wizard-test.sh",
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("git push origin main"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert!(mode & 0o111 != 0, "wizard should be executable");
        }
        assert!(emit_handoff_wizard(&[], "oah run x", &dir, "w.sh").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
