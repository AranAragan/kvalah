#[cfg(any(windows, feature = "memory-transfer-lab"))]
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

#[cfg(all(windows, feature = "memory-transfer-lab"))]
#[test]
fn fragment_sandbox_worker_requires_a_live_host_authority() -> std::io::Result<()> {
    let profile = tempfile::tempdir()?;
    fs::write(
        profile.path().join(".kvalah-desktop-lab"),
        b"kvalah-desktop-lab/1",
    )?;
    fs::write(profile.path().join("consumed"), b"7")?;
    let stopped = Command::new(env!("CARGO_BIN_EXE_kvalah-desktop"))
        .arg("--memory-fragment-sandbox-worker")
        .arg(profile.path())
        .args([
            "mt01-fragment",
            &"7".repeat(64),
            "7",
            &format!("Kvalah.MT01.Rx.{}", "8".repeat(32)),
            &"9".repeat(64),
            "25",
            "1",
        ])
        .env("PATH", "")
        .env("KVALAH_LAB_AUTHORITY_DIR", profile.path())
        .output()?;
    assert!(!stopped.status.success() && stopped.stdout.is_empty());
    let reason = String::from_utf8_lossy(&stopped.stderr);
    assert!(reason.contains("unmarked lab authority"), "{reason}");
    assert!(!reason.contains("appcontainer_launch"));
    assert_eq!(profile.path().read_dir()?.count(), 2);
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

#[cfg(feature = "memory-transfer-lab")]
#[test]
fn native_attempt_outcome_publishes_once_and_rechecks_the_verdict() -> std::io::Result<()> {
    use serde_json::json;
    use std::path::Path;

    let root = tempfile::tempdir()?;
    let facts = root.path().join("facts.json");
    let record = root.path().join("record.json");
    let tool = |action, paths: &[&Path]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kvalah-desktop"));
        command
            .current_dir(root.path())
            .arg("--memory-attempt-outcome")
            .arg(action)
            .args(paths)
            .env("PATH", "")
            .env_remove("KVALAH_LAB_AUTHORITY_DIR")
            .output()
    };
    let value = json!({
        "schema":2, "attempt":"case-0", "head":"1".repeat(40), "profile_digest":"2".repeat(64),
        "generation": 4, "phase":"executing", "expected":"stopped", "expected_reason":"cancelled",
        "reason":"cancelled", "runner_started":true, "runner_exit":1, "native_exit":1,
        "stop_requested":true, "stop_exit":0, "timestamps_ns":{
            "runner_start":1,"stop_requested":100,"stop_ack":109,"quiescent":310,"release":400
        }, "answers":0,"expected_answers":128,"artifact_present":false,"artifact_verified":false,
        "terminal_verified":false,"receipts_verified":true,"quiescent":true,"budget_settled":true,"released":true
    });
    let mut raw = b"\xef\xbb\xbf".to_vec();
    raw.extend(serde_json::to_vec(&value)?);
    fs::write(&facts, &raw)?;
    let missing_parent = root.path().join("missing").join("record.json");
    assert!(!tool("create", &[&facts, &missing_parent])?.status.success());
    assert!(!missing_parent.exists());
    assert_eq!(fs::read(&facts)?, raw);

    let created = tool("create", &[&facts, &record])?;
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let original = fs::read(&record)?;
    let mut decoded: serde_json::Value = serde_json::from_slice(&original)?;
    assert_eq!(decoded["work_outcome"], "stopped");
    assert_eq!(decoded["cleanup_outcome"], "confirmed");
    assert_eq!(decoded["stop_ack_ns"], 9);
    assert_eq!(decoded["test_verdict"], "PASS");
    assert!(tool("verify", &[&record])?.status.success());
    assert!(!tool("create", &[&facts, &record])?.status.success());
    assert_eq!(fs::read(&record)?, original);
    assert_eq!(root.path().read_dir()?.count(), 2);

    decoded["work_outcome"] = json!("delivered");
    fs::write(&record, serde_json::to_vec(&decoded)?)?;
    let rejected = tool("verify", &[&record])?;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("changed verdict"));
    Ok(())
}

#[test]
fn native_stand_readiness_keeps_the_read_only_exit_contract() -> std::io::Result<()> {
    let root = tempfile::tempdir()?;
    let config = root.path().join("stand.json");
    std::fs::write(&config, br#"{"devices":[{"role":"msi","device_present":true,"artifact_present":false,"contract_compatible":true},{"role":"unknown"}]}"#)?;
    let report = Command::new(env!("CARGO_BIN_EXE_kvalah-desktop"))
        .current_dir(root.path())
        .env("PATH", "")
        .env_remove("KVALAH_LAB_AUTHORITY_DIR")
        .arg("--memory-stand-readiness")
        .arg(&config)
        .output()?;
    if cfg!(feature = "memory-transfer-lab") {
        assert_eq!(report.status.code(), Some(3));
        let observed: serde_json::Value = serde_json::from_slice(&report.stdout)?;
        assert_eq!(
            observed,
            serde_json::json!({
                "kind":"stand-readiness","physical":"NOT_RUN","granted":false,"model_started":false,
                "product_connection_opened":false,"quota_debited":false,
                "missing":[{"role":"msi","missing":"artifact"},{"role":"unknown","missing":"roster"}]
            })
        );
    } else {
        assert!(!report.status.success() && report.stdout.is_empty());
    }
    assert_eq!(root.path().read_dir()?.count(), 1);
    Ok(())
}
