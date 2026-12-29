//! Keeps `backend/resources/support/kb.json` fresh against its sources (T-346).
//!
//! Runs `scripts/support/build_kb.py --check` from the repository root; the
//! builder re-renders the KB from `specs/support/faq.md`, the public site
//! pages, the user docs and the published docs sources and exits non-zero if
//! the committed JSON differs. Skipped cleanly when `python3` is unavailable.

use std::path::PathBuf;
use std::process::Command;

#[test]
fn support_kb_is_fresh_against_sources() {
    let Some(root) = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().map(PathBuf::from) else {
        return;
    };
    let script = root.join("scripts/support/build_kb.py");
    if !script.exists() {
        return;
    }
    let output = match Command::new("python3")
        .arg(&script)
        .arg("--root")
        .arg(&root)
        .arg("--check")
        .output()
    {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => panic!("failed to run {}: {err}", script.display()),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "support KB is stale — run `python3 scripts/support/build_kb.py`\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("support KB up to date"),
        "unexpected builder output: {stdout}{stderr}"
    );
}
