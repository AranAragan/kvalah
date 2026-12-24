//! Verify local release and successor acquisition from original captures.
use super::{
    CAPTURE_ACCEPTED_RECEIPT, CaptureAnchors, CaptureInspection, DOCUMENT_LIMIT, inspect_capture,
    load_capture_request, read_member,
};
use kvalah_memory_lab::stop_evidence::{AckAnchor, ReviewedAck, verify_acknowledgement};
use kvalah_storage::Directory;
use serde_json::{Value, json};
use std::{ffi::OsString, io, path::Path};

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn digest(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| {
        text.len() == 64
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn capture(
    path: &Path,
    anchors_path: &Path,
    stopped: bool,
) -> io::Result<(Value, CaptureInspection)> {
    let directory = Directory::open(path).map_err(io::Error::other)?;
    let mut anchors: CaptureAnchors =
        serde_json::from_slice(&read_member(anchors_path, 16 * 1024)?)?;
    if stopped
        && (anchors.accepted_sha256.is_some()
            || directory
                .read(CAPTURE_ACCEPTED_RECEIPT, DOCUMENT_LIMIT)
                .map_err(io::Error::other)?
                .is_some())
    {
        return Err(invalid("prior Stop capture contains an accepted receipt"));
    }
    let request = load_capture_request(&directory, &anchors.request_sha256)?;
    // This view verifies local resource custody independently of score acceptance.
    anchors.accepted_sha256 = None;
    Ok((request, inspect_capture(&directory, &anchors, None)?))
}

fn same_host(
    previous: &Value,
    next: &Value,
    previous_generation: &str,
    new_generation: &str,
    ack: &AckAnchor,
) -> bool {
    previous_generation == ack.generation
        && new_generation != previous_generation
        && previous["config"] == ack.config
        && previous["consent"] == ack.consent
        && digest(&next["consent"]).is_some_and(|value| value != ack.consent)
        && ["identity", "desktop", "protocol"]
            .iter()
            .all(|field| digest(&previous[field]).is_some_and(|value| next[field] == value))
}

fn ordered(ack: u64, terminal: u64, release: u64, admitted: u64, owners: (u64, u64)) -> bool {
    ack <= terminal && terminal <= release && release <= admitted && owners.0 < owners.1
}

struct WireRelease {
    owner: u64,
    terminal: u64,
    drained: u64,
    released: u64,
}

fn wire_release(
    capture: &CaptureInspection,
    anchor: &AckAnchor,
    ack: &ReviewedAck,
) -> io::Result<WireRelease> {
    let receiver = anchor
        .receiver
        .as_ref()
        .ok_or_else(|| invalid("wire Stop readmission requires independent receiver anchors"))?;
    if capture.request_sha256 != receiver.request_sha256
        || capture.supervisor_sha256.as_deref() != Some(&receiver.supervisor_sha256)
        || capture.supervisor_success != Some(false)
        || capture.local_job_empty != Some(true)
        || capture.protected_cuda_spawn_observed != Some(false)
        || capture.fragment_responses_incomplete
    {
        return Err(invalid(
            "wire Stop needs an anchored failed Job before CUDA launch",
        ));
    }
    capture
        .fragment_responses
        .get(&receiver.run)
        .ok_or_else(|| invalid("wire Stop has no observed receiver interruption"))?
        .stop_phase_ms(receiver, ack)?;
    let admission = capture
        .transfer_admission
        .as_ref()
        .ok_or_else(|| invalid("wire Stop has no anchored original transfer reservation"))?;
    let released = capture
        .transfer_release_qpc_ns
        .as_deref()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| invalid("wire Stop has no verified transfer release"))?;
    let (terminal, drained) = capture
        .owner_observation
        .as_ref()
        .filter(|owner| owner.release().is_none() && !owner.exit_success)
        .and_then(|owner| owner.terminal_and_drain())
        .ok_or_else(|| invalid("wire Stop requires the failed supervisor root and its drain"))?;
    Ok(WireRelease {
        owner: admission.owner_generation,
        terminal,
        drained,
        released,
    })
}

impl WireRelease {
    fn precedes(&self, persisted: u64, admitted: u64, successor_owner: u64) -> bool {
        persisted <= self.released
            && self.released <= self.terminal
            && self.terminal <= self.drained
            && self.drained <= admitted
            && self.owner < successor_owner
    }
}

pub(crate) fn cli(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let args: Vec<_> = args.collect();
    let [
        stopped_path,
        stopped_anchors,
        next_path,
        next_anchors,
        ack_dir,
        ack_anchors,
    ] = args.as_slice()
    else {
        return Err(invalid(
            "expected stopped and successor captures with anchors, original ACK directory and ACK anchors",
        ));
    };
    let (previous_request, previous) =
        capture(Path::new(stopped_path), Path::new(stopped_anchors), true)?;
    let (next_request, next) = capture(Path::new(next_path), Path::new(next_anchors), false)?;
    let expected_ack: AckAnchor =
        serde_json::from_slice(&read_member(Path::new(ack_anchors), 8192)?)?;
    if !same_host(
        &previous_request["binding"],
        &next_request["binding"],
        &previous.generation,
        &next.generation,
        &expected_ack,
    ) {
        return Err(invalid(
            "Stop acknowledgement and new admission must bind distinct grants on the same host and build",
        ));
    }
    let ack_directory = Directory::open(Path::new(ack_dir)).map_err(io::Error::other)?;
    let ack = verify_acknowledgement(&expected_ack, |file| {
        ack_directory
            .read(file, 8192)
            .map_err(io::Error::other)?
            .ok_or_else(|| invalid("original Stop acknowledgement member is missing"))
    })?;
    let persisted = ack
        .clock
        .as_ref()
        .and_then(|clock| clock.persisted_qpc_ns.parse::<u64>().ok())
        .ok_or_else(|| invalid("readmission needs the original Stop acknowledgement QPC"))?;
    let successor = next
        .transfer_admission
        .ok_or_else(|| invalid("readmission needs an anchored successor transfer reservation"))?;
    let admitted = successor
        .observed_qpc_ns
        .parse::<u64>()
        .map_err(io::Error::other)?;
    let (owner, terminal, release, wire_drained) =
        if matches!(ack.phase.as_str(), "before-first-byte" | "partial-frame") {
            let wire = wire_release(&previous, &expected_ack, &ack)?;
            if !wire.precedes(persisted, admitted, successor.owner_generation) {
                return Err(invalid(
                    "wire Stop successor predates verified transfer release or root drain",
                ));
            }
            (wire.owner, wire.terminal, wire.released, Some(wire.drained))
        } else {
            let observation = previous
                .owner_observation
                .as_ref()
                .ok_or_else(|| invalid("readmission needs a verified prior owner release"))?;
            if observation.exit_success || previous.supervisor_success == Some(true) {
                return Err(invalid(
                    "prior Stop conflicts with a successful native terminal",
                ));
            }
            let (owner, terminal, release) = observation
                .release()
                .ok_or_else(|| invalid("readmission needs a verified prior owner release"))?;
            if !ordered(
                persisted,
                terminal,
                release,
                admitted,
                (owner, successor.owner_generation),
            ) {
                return Err(invalid(
                    "owner release or successor admission disagrees with the native Stop sequence",
                ));
            }
            (owner, terminal, release, None)
        };
    let mut report = json!({
        "schema":1, "kind":"native_msi_stop_readmission",
        "stop_generation":previous.generation, "next_generation":next.generation,
        "prior_owner_generation":owner, "next_owner_generation":successor.owner_generation,
        "stop_ack_sha256":ack.sha256, "stop_ack_persisted_qpc_ns":persisted.to_string(),
        "prior_terminal_qpc_ns":terminal.to_string(), "prior_release_qpc_ns":release.to_string(),
        "next_admission_qpc_ns":successor.observed_qpc_ns,
    });
    if let Some(drained) = wire_drained {
        report["prior_supervisor_drained_qpc_ns"] = json!(drained.to_string());
    }
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_successor_requires_both_transfer_release_and_outer_job_drain() {
        let witness = WireRelease {
            owner: 11,
            released: 20,
            terminal: 22,
            drained: 25,
        };
        assert!(witness.precedes(19, 25, 12));
        assert!(!witness.precedes(19, 24, 12));
        assert!(!witness.precedes(21, 30, 12));
        assert!(!witness.precedes(19, 30, 11));
    }

    #[test]
    fn stopped_capture_rejects_an_accepted_receipt() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let anchors = temp.path().join("anchors.json");
        let scope = json!({"request_sha256":"b".repeat(64)});
        std::fs::write(&anchors, serde_json::to_vec(&scope)?)?;
        let receipt = temp.path().join(CAPTURE_ACCEPTED_RECEIPT);
        std::fs::write(&receipt, b"test receipt")?;
        let refused = capture(temp.path(), &anchors, true)
            .err()
            .expect("prior receipt must stop review");
        assert_eq!(
            refused.to_string(),
            "prior Stop capture contains an accepted receipt"
        );
        std::fs::remove_file(&receipt)?;
        let mut scope = scope;
        scope["accepted_sha256"] = json!("c".repeat(64));
        std::fs::write(&anchors, serde_json::to_vec(&scope)?)?;
        let refused = capture(temp.path(), &anchors, true)
            .err()
            .expect("prior receipt anchor must stop review");
        assert_eq!(
            refused.to_string(),
            "prior Stop capture contains an accepted receipt"
        );
        Ok(())
    }

    #[test]
    fn readmission_cannot_precede_release_or_reuse_an_owner_or_grant() {
        assert!(ordered(10, 20, 30, 30, (3, 4)));
        assert!(!ordered(10, 20, 30, 29, (3, 4)));
        assert!(!ordered(21, 20, 30, 31, (3, 4)));
        assert!(!ordered(10, 20, 30, 31, (3, 3)));
        let ack = AckAnchor {
            phase: "executing".into(),
            generation: "8".into(),
            config: "a".repeat(64),
            consent: "b".repeat(64),
            sha256: "c".repeat(64),
            clock_sha256: None,
            receiver: None,
            cuda: None,
            owner_wait: None,
        };
        let previous = json!({
            "config":ack.config, "consent":ack.consent,
            "identity":"d".repeat(64), "desktop":"e".repeat(64), "protocol":"f".repeat(64),
        });
        let mut next = previous.clone();
        next["consent"] = json!("1".repeat(64));
        assert!(same_host(&previous, &next, "8", "9", &ack));
        assert!(!same_host(&previous, &next, "8", "8", &ack));
        assert!(!same_host(&previous, &previous, "8", "9", &ack));
        next["identity"] = json!("2".repeat(64));
        assert!(!same_host(&previous, &next, "8", "9", &ack));
    }
}
