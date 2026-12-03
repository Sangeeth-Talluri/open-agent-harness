//! Rich-UI contract tests: when stdout is piped (not a TTY),
//! the CLI's output must stay the legacy plain rendering — in
//! particular it must contain no ANSI escape sequences, so
//! scripts and other tools can keep parsing it. The styled
//! rendering is a TTY-only dress over the same facts.

use std::path::PathBuf;
use std::process::Command;

fn oah_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oah"))
}

fn run(args: &[&str], cwd: &std::path::Path, envs: &[(&str, &str)]) -> (String, String) {
    let mut cmd = Command::new(oah_bin());
    cmd.args(args).current_dir(cwd);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run oah");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn piped_doctor_and_skills_list_have_no_ansi() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let (stdout, _) = run(&["doctor"], &root, &[]);
    assert!(
        !stdout.contains('\x1b'),
        "piped doctor output must be plain, got escapes:\n{stdout}"
    );
    assert!(stdout.starts_with("oah "), "legacy first line: {stdout}");

    let (stdout, _) = run(&["skills", "list"], &root, &[]);
    assert!(
        !stdout.contains('\x1b'),
        "piped skills list must be plain, got escapes:\n{stdout}"
    );
    assert!(
        stdout.contains("coding-discipline"),
        "the built-in skills are listed: {stdout}"
    );
}

#[test]
fn no_color_env_and_flag_strip_preview_ansi() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // `oah ui preview` forces rich layout even when piped, but
    // NO_COLOR must still strip every escape sequence.
    let (stdout, _) = run(&["ui", "preview"], &root, &[("NO_COLOR", "1")]);
    assert!(
        !stdout.contains('\x1b'),
        "NO_COLOR preview must have no ANSI:\n{stdout}"
    );
    assert!(stdout.contains("[PASS]"), "chips degrade to brackets: {stdout}");
    // Same for the global --no-color flag.
    let (stdout, _) = run(&["--no-color", "ui", "preview"], &root, &[]);
    assert!(
        !stdout.contains('\x1b'),
        "--no-color preview must have no ANSI:\n{stdout}"
    );
    // And OAH_ASCII forces ASCII box drawing in the preview.
    let (stdout, _) = run(&["ui", "preview"], &root, &[("OAH_ASCII", "1")]);
    assert!(
        !stdout.contains('╭'),
        "OAH_ASCII preview must not draw unicode boxes:\n{stdout}"
    );
    assert!(stdout.contains('+'), "ascii corners appear: {stdout}");
}

#[test]
fn piped_map_show_stays_plain() {
    // The map tree is a TTY rendering; piped `map show` keeps
    // the legacy render_map text.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let (stdout, _) = run(&["map", "show", "no-such-map-xyz"], &root, &[]);
    assert!(!stdout.contains('\x1b'), "piped map show is plain: {stdout}");
    assert!(
        stdout.contains("no map 'no-such-map-xyz'"),
        "legacy missing-map line: {stdout}"
    );
}
