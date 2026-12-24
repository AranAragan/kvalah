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
        "--memory-ui-qualification-observe-window",
        "--memory-ui-qualification-phone-prepare",
        "--memory-ui-qualification-run",
        "--memory-ui-qualification-owned",
        "--memory-ui-qualification-result",
        "--memory-short-ui-stop-observe",
        "--memory-short-phone-status",
        "--memory-short-phone-qualify",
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
    assert!(!profile.path().join("mt013-phone-start-issued").exists());
    assert!(
        !profile
            .path()
            .join("mt013-cache-phone-start-issued")
            .exists()
    );
    assert_eq!(profile.path().read_dir()?.count(), 2);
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
fn quota_calibration_replays_the_raw_ledger_and_rejects_mutations() -> std::io::Result<()> {
    use kvalah_protocol::hash::{sha256, sha256_reader};
    use serde_json::{Value, json};

    let root = tempfile::tempdir()?;
    let primary = root.path().join("primary");
    let anchor_file = root.path().join("anchors.json");
    let tool = |action| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kvalah-desktop"));
        command
            .arg(action)
            .env("PATH", "")
            .env_remove("KVALAH_LAB_AUTHORITY_DIR");
        command
    };
    let output = tool("--memory-quota-calibration").arg(&primary).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let original = fs::read(primary.join("CALIBRATION.json"))?;
    let fixture: Value = serde_json::from_slice(&original)?;
    let native = fs::File::open(env!("CARGO_BIN_EXE_kvalah-desktop"))?;
    assert_eq!(
        fixture["collector_sha256"],
        sha256_reader(native)?.to_string()
    );
    let files = [
        "initial.json",
        "backward-day.json",
        "forward-roll.json",
        "restart.json",
        "lot-rejected.json",
        "zero-wire.json",
        "duplicate-receipt.json",
        "unknown-wire.json",
    ];
    let mut anchors = json!({
        "origin": "isolated_quota_calibration",
        "commit": "1".repeat(40),
        "tree": "2".repeat(40),
        "collector_sha256": "3".repeat(64),
        "snapshots": {},
    });
    for file in files {
        anchors["snapshots"][file] = json!(sha256(&fs::read(primary.join(file))?).to_string());
    }
    let journal = primary.join("TRANSITIONS.json");
    let original_journal = fs::read(&journal)?;
    anchors["journal_sha256"] = json!(sha256(&original_journal).to_string());
    fs::write(&anchor_file, serde_json::to_vec(&anchors)?)?;
    let review = |path: &std::path::Path| {
        tool("--memory-review-quota-calibration")
            .arg(path)
            .arg(&anchor_file)
            .output()
    };
    let accepted = review(&primary)?;
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    let report: Value = serde_json::from_slice(&accepted.stdout)?;
    assert_eq!(report["physical_observation"], false);
    assert_eq!(report["quota_gate_credit"], false);
    assert_eq!(report["transaction_journal_verified"], true);
    assert_eq!(
        report["primary_snapshots"]["zero-wire.json"]["charged_bytes"],
        0
    );
    assert_eq!(
        report["primary_snapshots"]["unknown-wire.json"]["charged_bytes"],
        1_846_033
    );

    let mut changed: Value = serde_json::from_slice(&original_journal)?;
    changed[0]["day"] = json!(3041);
    let changed = serde_json::to_vec(&changed)?;
    fs::write(&journal, &changed)?;
    anchors["journal_sha256"] = json!(sha256(&changed).to_string());
    fs::write(&anchor_file, serde_json::to_vec(&anchors)?)?;
    let result = review(&primary)?;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("primary quota transaction differs"));
    fs::write(&journal, &original_journal)?;
    anchors["journal_sha256"] = json!(sha256(&original_journal).to_string());
    fs::write(&anchor_file, serde_json::to_vec(&anchors)?)?;

    let altered = root.path().join("altered");
    fs::create_dir(&altered)?;
    for file in files.into_iter().filter(|file| *file != "restart.json") {
        fs::copy(primary.join(file), altered.join(file))?;
    }
    let missing = review(&altered)?;
    assert!(String::from_utf8_lossy(&missing.stderr).contains("missing primary quota snapshot"));
    let replacement = fs::read(primary.join("backward-day.json"))?;
    fs::write(altered.join("restart.json"), &replacement)?;
    let mixed = review(&altered)?;
    assert!(String::from_utf8_lossy(&mixed.stderr).contains("quota snapshot hash differs"));
    anchors["snapshots"]["restart.json"] = json!(sha256(&replacement).to_string());
    fs::write(&anchor_file, serde_json::to_vec(&anchors)?)?;
    let inconsistent = review(&altered)?;
    assert!(!inconsistent.status.success() && inconsistent.stdout.is_empty());
    assert!(String::from_utf8_lossy(&inconsistent.stderr).contains("quota snapshot state differs"));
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
