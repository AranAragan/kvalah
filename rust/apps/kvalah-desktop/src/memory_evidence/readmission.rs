//! Verify local release and successor acquisition from original captures.
use super::{
    CaptureAnchors, CaptureInspection, inspect_capture, load_capture_request, read_member,
};
use kvalah_memory_lab::stop_evidence::{AckAnchor, verify_acknowledgement};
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

fn capture(path: &Path, anchors_path: &Path) -> io::Result<(Value, CaptureInspection)> {
    let directory = Directory::open(path).map_err(io::Error::other)?;
    let mut anchors: CaptureAnchors =
        serde_json::from_slice(&read_member(anchors_path, 16 * 1024)?)?;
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
        capture(Path::new(stopped_path), Path::new(stopped_anchors))?;
    let (next_request, next) = capture(Path::new(next_path), Path::new(next_anchors))?;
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
        .and_then(|clock| clock.persisted_qpc_ns.parse::<u64>().ok())
        .ok_or_else(|| invalid("readmission needs the original Stop acknowledgement QPC"))?;
    let (owner, terminal, release) = previous
        .owner_observation
        .as_ref()
        .and_then(|observation| observation.release())
        .ok_or_else(|| invalid("readmission needs a verified prior owner release"))?;
    let successor = next
        .transfer_admission
        .ok_or_else(|| invalid("readmission needs an anchored successor transfer reservation"))?;
    let admitted = successor
        .observed_qpc_ns
        .parse::<u64>()
        .map_err(io::Error::other)?;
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
    let report = json!({
        "schema":1, "kind":"native_msi_stop_readmission",
        "stop_generation":previous.generation, "next_generation":next.generation,
        "prior_owner_generation":owner, "next_owner_generation":successor.owner_generation,
        "stop_ack_sha256":ack.sha256, "stop_ack_persisted_qpc_ns":persisted.to_string(),
        "prior_terminal_qpc_ns":terminal.to_string(), "prior_release_qpc_ns":release.to_string(),
        "next_admission_qpc_ns":successor.observed_qpc_ns,
    });
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
