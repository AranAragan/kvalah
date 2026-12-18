#![cfg(windows)]

use std::{fs, process::Command};

#[test]
fn accounting_commands_reach_only_the_enabled_laboratory_path() -> std::io::Result<()> {
    let profile = tempfile::tempdir()?;
    fs::write(
        profile.path().join(".kvalah-desktop-lab"),
        b"kvalah-desktop-lab/1",
    )?;
    fs::write(profile.path().join("memory.json"), b"{")?;
    for mode in [
        "--cache-run",
        "--memory-observe-duty",
        "--memory-run",
        "--memory-stop",
        "--memory-traffic-reserve",
        "--memory-traffic-finish",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_kvalah-desktop"))
            .arg(profile.path())
            .arg(mode)
            .env_remove("KVALAH_LAB_AUTHORITY_DIR")
            .output()?;
        assert!(!output.status.success() && output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        let expected = if cfg!(feature = "memory-transfer-lab") {
            "lab authority denied"
        } else {
            "unexpected argument"
        };
        assert!(error.contains(expected), "{mode}: {error}");
    }
    assert!(!profile.path().join("revoked").exists());
    assert!(!profile.path().join("consumed").exists());
    assert!(!profile.path().join("wire-request-v2.json").exists());
    assert!(!profile.path().join(".memory-transition-lock").exists());
    Ok(())
}
