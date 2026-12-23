#[cfg(windows)]
use std::fs;
use std::process::Command;

#[cfg(windows)]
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

#[test]
fn quota_calibration_is_opt_in_and_has_no_physical_credit() -> std::io::Result<()> {
    let root = tempfile::tempdir()?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_kvalah-desktop"));
    command
        .current_dir(root.path())
        .env_remove("KVALAH_LAB_AUTHORITY_DIR")
        .arg("--memory-quota-calibration");
    let output = command.output()?;
    if cfg!(feature = "memory-transfer-lab") {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(value["kind"], "isolated_quota_calibration");
        assert_eq!(value["physical_observation"], false);
        assert_eq!(value["simulated_zero_wire"]["charged_bytes"], 0);
        assert_eq!(value["simulated_unknown_wire"]["charged_bytes"], 1_846_033);
        assert_eq!(value["simulated_unknown_wire"]["open_reservations"], 0);
    } else {
        assert!(!output.status.success() && output.stdout.is_empty());
    }
    let extra = command.arg(root.path()).output()?;
    assert!(!extra.status.success() && extra.stdout.is_empty());
    assert!(root.path().read_dir()?.next().is_none());
    Ok(())
}
