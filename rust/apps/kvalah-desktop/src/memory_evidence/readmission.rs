//! Verify local release and successor acquisition from original captures.
use super::{
    CAPTURE_ACCEPTED_RECEIPT, CaptureAnchors, CaptureInspection, DOCUMENT_LIMIT, inspect_capture,
    load_capture_request, read_member, stop_probe,
};
use kvalah_memory_lab::stop_evidence::{AckAnchor, ReviewedAck, verify_acknowledgement};
use kvalah_protocol::hash::sha256;
use kvalah_storage::Directory;
use serde::Deserialize;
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

#[cfg(test)]
fn capture(
    path: &Path,
    anchors_path: &Path,
    stopped: bool,
) -> io::Result<(Value, CaptureInspection)> {
    let directory = Directory::open(path).map_err(io::Error::other)?;
    read_capture(
        &directory,
        serde_json::from_slice(&read_member(anchors_path, 16 * 1024)?)?,
        stopped,
    )
}

fn read_capture(
    directory: &Directory,
    mut anchors: CaptureAnchors,
    stopped: bool,
) -> io::Result<(Value, CaptureInspection)> {
    if stopped
        && (anchors.accepted_sha256.is_some()
            || directory
                .read(CAPTURE_ACCEPTED_RECEIPT, DOCUMENT_LIMIT)
                .map_err(io::Error::other)?
                .is_some())
    {
        return Err(invalid("prior Stop capture contains an accepted receipt"));
    }
    let request = load_capture_request(directory, &anchors.request_sha256)?;
    // This view verifies local resource custody independently of score acceptance.
    anchors.accepted_sha256 = None;
    Ok((request, inspect_capture(directory, &anchors, None)?))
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

fn review(
    stopped: &Directory,
    (previous_request, previous): (Value, CaptureInspection),
    (next_request, next): (Value, CaptureInspection),
    expected: &AckAnchor,
    ack: &ReviewedAck,
) -> io::Result<Value> {
    if !same_host(
        &previous_request["binding"],
        &next_request["binding"],
        &previous.generation,
        &next.generation,
        expected,
    ) {
        return Err(invalid(
            "Stop acknowledgement and new admission must bind distinct grants on the same host and build",
        ));
    }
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
    let (owner, terminal, release, prior_drained) = if ack.phase == "before-owner" {
        let wait = stop_probe::observed_owner_wait(stopped, &previous, expected, ack)?;
        if !ordered(
            persisted,
            wait.terminal,
            wait.drained,
            admitted,
            (wait.idle_fence, successor.owner_generation),
        ) {
            return Err(invalid(
                "before-owner Stop successor predates root drain or reuses the idle fence",
            ));
        }
        (wait.idle_fence, wait.terminal, None, Some(wait.drained))
    } else if matches!(ack.phase.as_str(), "before-first-byte" | "partial-frame") {
        let wire = wire_release(&previous, expected, ack)?;
        if !wire.precedes(persisted, admitted, successor.owner_generation) {
            return Err(invalid(
                "wire Stop successor predates verified transfer release or root drain",
            ));
        }
        (
            wire.owner,
            wire.terminal,
            Some(wire.released),
            Some(wire.drained),
        )
    } else {
        let cuda = expected
            .cuda
            .as_ref()
            .ok_or_else(|| invalid("CUDA Stop needs independent launch and phase evidence"))?;
        if previous.request_sha256 != cuda.request_sha256
            || previous.supervisor_sha256.as_deref() != Some(&cuda.supervisor_sha256)
            || previous.supervisor_success != Some(false)
            || previous.local_job_empty != Some(true)
            || previous.protected_cuda_spawn_observed != Some(true)
        {
            return Err(invalid(
                "CUDA Stop release belongs to a different protected Job",
            ));
        }
        kvalah_memory_lab::stop_evidence::verify_cuda_phase(
            &stop_probe::checked_diagnostics(stopped, &previous)?,
            cuda,
            ack,
        )?;
        let observation = previous
            .owner_observation
            .as_ref()
            .ok_or_else(|| invalid("readmission needs a verified prior owner release"))?;
        if observation.exit_success {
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
        let (_, drained) = observation
            .terminal_and_drain()
            .ok_or_else(|| invalid("CUDA Stop lacks the original root drain"))?;
        (owner, terminal, Some(release), Some(drained))
    };
    let mut report = json!({
        "schema":1, "kind":"native_msi_stop_readmission",
        "stop_generation":previous.generation, "next_generation":next.generation,
        "next_owner_generation":successor.owner_generation,
        "stop_ack_sha256":ack.sha256, "stop_ack_persisted_qpc_ns":persisted.to_string(),
        "prior_terminal_qpc_ns":terminal.to_string(),
        "next_admission_qpc_ns":successor.observed_qpc_ns,
    });
    if let Some(release) = release {
        report["prior_owner_generation"] = json!(owner);
        report["prior_release_qpc_ns"] = json!(release.to_string());
    } else {
        report["prior_idle_fence_generation"] = json!(owner);
    }
    if let Some(drained) = prior_drained {
        report["prior_supervisor_drained_qpc_ns"] = json!(drained.to_string());
    }
    Ok(report)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrimarySources {
    next_generation: String,
    stopped: CaptureAnchors,
    successor: CaptureAnchors,
}

pub(super) fn primary(
    captures: &Directory,
    stopped: &Directory,
    expected: &AckAnchor,
    ack: &ReviewedAck,
    attempt: &Value,
) -> io::Result<()> {
    let pin = expected
        .readmission_sha256
        .as_deref()
        .ok_or_else(|| invalid("independent Stop readmission source pins missing"))?;
    let raw = stopped
        .read("READMISSION-SOURCES.json", 32 * 1024)
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("original Stop readmission source manifest missing"))?;
    if sha256(&raw).to_string() != pin {
        return Err(invalid("original Stop readmission source manifest changed"));
    }
    let sources: PrimarySources = serde_json::from_slice(&raw)?;
    if !sources
        .next_generation
        .parse::<u64>()
        .is_ok_and(|value| value > 0 && value.to_string() == sources.next_generation)
        || attempt["next_generation"] != sources.next_generation
    {
        return Err(invalid(
            "Stop successor generation differs from its independent source",
        ));
    }
    let successor = captures
        .child(&sources.next_generation, false)
        .map_err(io::Error::other)?;
    let next = read_capture(&successor, sources.successor, false)?;
    if next.1.generation != sources.next_generation {
        return Err(invalid(
            "Stop successor capture belongs to a different generation",
        ));
    }
    let observed = review(
        stopped,
        read_capture(stopped, sources.stopped, true)?,
        next,
        expected,
        ack,
    )?;
    if attempt["readmission"] != observed {
        return Err(invalid(
            "Stop report differs from the original release and successor admission",
        ));
    }
    Ok(())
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
        output @ ..,
    ] = args.as_slice()
    else {
        return Err(invalid(
            "expected stopped and successor captures with anchors, original ACKs, ACK anchors and optional new source manifest",
        ));
    };
    if output.len() > 1 {
        return Err(invalid(
            "expected at most one new readmission source manifest",
        ));
    }
    let stopped = Directory::open(Path::new(stopped_path)).map_err(io::Error::other)?;
    let stopped_document = kvalah_memory_lab::pilot_score::parse_unique_json(&read_member(
        Path::new(stopped_anchors),
        16 * 1024,
    )?)?;
    let next_document = kvalah_memory_lab::pilot_score::parse_unique_json(&read_member(
        Path::new(next_anchors),
        16 * 1024,
    )?)?;
    let previous = read_capture(
        &stopped,
        serde_json::from_value(stopped_document.clone())?,
        true,
    )?;
    let successor = Directory::open(Path::new(next_path)).map_err(io::Error::other)?;
    let next = read_capture(
        &successor,
        serde_json::from_value(next_document.clone())?,
        false,
    )?;
    let expected: AckAnchor = serde_json::from_slice(&read_member(Path::new(ack_anchors), 8192)?)?;
    let ack_directory = Directory::open(Path::new(ack_dir)).map_err(io::Error::other)?;
    let ack = verify_acknowledgement(&expected, |file| {
        ack_directory
            .read(file, 8192)
            .map_err(io::Error::other)?
            .ok_or_else(|| invalid("original Stop acknowledgement member is missing"))
    })?;
    let report = review(&stopped, previous, next, &expected, &ack)?;
    if let Some(output) = output.first() {
        let bundle = json!({
            "next_generation":report["next_generation"],
            "stopped":stopped_document,"successor":next_document,
        });
        super::write_member(Path::new(output), &serde_json::to_vec_pretty(&bundle)?)?;
    }
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_record(dir: &Directory, name: &str, record: &Value) -> io::Result<String> {
        let bytes = serde_json::to_vec(record)?;
        dir.create(name, &bytes).map_err(io::Error::other)?;
        Ok(sha256(&bytes).to_string())
    }

    #[test]
    fn prior_idle_fence_and_native_successor_are_enough_for_before_owner_readmission()
    -> io::Result<()> {
        use kvalah_memory_lab::stop_evidence::{ACK_CLOCK, AckClock, OwnerWaitAnchor};

        let home = tempfile::tempdir()?;
        let captures = Directory::open(home.path()).map_err(io::Error::other)?;
        let old = captures.child("3", true).map_err(io::Error::other)?;
        let next = captures.child("4", true).map_err(io::Error::other)?;
        let primary = next
            .child("transfer-primary", true)
            .map_err(io::Error::other)?;
        let binding = json!({
            "generation":"3","selection":"score-short","desktop":"a".repeat(64),"route":"b".repeat(64),
            "config":"c".repeat(64),"consent":"d".repeat(64),"identity":"e".repeat(64),
            "protocol":"f".repeat(64),
        });
        let request = json!({"event":"protected_launch_requested","binding":binding});
        let request_pin = write_record(&old, "LAUNCH-REQUEST.json", &request)?;
        let terminal = |stage, success, at| {
            json!({"schema":1,"stage":stage,"generation":"3","root_pid":19,"request_sha256":request_pin,
                "owner_generation":null,"exit_success":success,"qpc_ns":at})
        };
        let terminal_pin = write_record(
            &old,
            "owner-terminal.json",
            &terminal("terminal", Some(false), "140"),
        )?;
        let drained_pin = write_record(
            &old,
            "owner-quiescent.json",
            &terminal("quiescent", None, "160"),
        )?;
        let wait = |phase, at, boot, revoked| {
            json!({"event":phase,"generation":"3","config":binding["config"],"consent":binding["consent"],
                "pid":19,"fence_generation":9,"boot_ms":boot,"qpc_ns":at,
                "ownership_unchanged":true,"revocation_observed":revoked,"consumed":false})
        };
        let start = wait("mt013-before-owner-waiting", "100", 50, false);
        let end = wait("mt013-before-owner-wait-ended", "130", 54, true);
        let diagnostic = format!("{start}\n{end}\n");
        old.create("NATIVE-DIAGNOSTICS.log", diagnostic.as_bytes())
            .map_err(io::Error::other)?;
        old.create("NATIVE-FRAMES.ndjson", b"")
            .map_err(io::Error::other)?;
        let supervisor_pin = write_record(
            &old,
            "SUPERVISOR.json",
            &json!({
                "event":"protected_supervisor_observation","generation":"3","request_sha256":request_pin,
                "observation":{"job_empty":true,"success":false,
                    "diagnostics":{"bytes":diagnostic.len(),"sha256":sha256(diagnostic.as_bytes()).to_string()},
                    "signed_frames":{"bytes":0,"sha256":sha256(b"").to_string()}},
            }),
        )?;
        let mut next_binding = binding.clone();
        next_binding["generation"] = json!("4");
        next_binding["consent"] = json!("1".repeat(64));
        let next_pin = write_record(
            &next,
            "LAUNCH-REQUEST.json",
            &json!({"event":"protected_launch_requested","binding":next_binding}),
        )?;
        let reservation = write_record(
            &primary,
            "quota-reserved.json",
            &json!({
                "schema":2,"role":"msi","generation":"4","desktop_sha256":next_binding["desktop"],
                "route":next_binding["route"],"available":60,"reserved_observed_qpc_ns":"165",
                "requests":[["short/4/rog",60]],
                "write":{"day":7,"pid":24,"durable_elapsed_ns":0,"before":null,
                    "after":r#"{"day":7,"operations":{"short/4/rog":{"reserved":60,"settled":null}}}"#},
            }),
        )?;
        let admitted = write_record(
            &primary,
            "transfer-admission.json",
            &json!({
                "schema":1,"workload":"model-transfer","generation":"4","owner_generation":10,
                "root_pid":24,"request_sha256":next_pin,"config":next_binding["config"],
                "route":next_binding["route"],"consent":next_binding["consent"],
                "reservation_sha256":reservation,"observed_qpc_ns":"170",
            }),
        )?;
        let pins = write_record(
            &old,
            "READMISSION-SOURCES.json",
            &json!({
                "next_generation":"4",
                "stopped":{"request_sha256":request_pin,"supervisor_sha256":supervisor_pin},
                "successor":{"request_sha256":next_pin,"transfer_admission_sha256":admitted},
            }),
        )?;
        let anchor = AckAnchor {
            phase: "before-owner".into(),
            generation: "3".into(),
            config: "c".repeat(64),
            consent: "d".repeat(64),
            sha256: "2".repeat(64),
            clock_sha256: None,
            receiver: None,
            cuda: None,
            owner_wait: Some(OwnerWaitAnchor {
                request_sha256: request_pin,
                supervisor_sha256: supervisor_pin,
                terminal_sha256: terminal_pin,
                quiescent_sha256: drained_pin,
                pid: 19,
            }),
            readmission_sha256: Some(pins),
        };
        let mut ack = ReviewedAck {
            phase: anchor.phase.clone(),
            generation: anchor.generation.clone(),
            sha256: anchor.sha256.clone(),
            ingress_ms: 51,
            ack_ms: 52,
            clock: Some(AckClock {
                schema: 1,
                clock: ACK_CLOCK.into(),
                generation: anchor.generation.clone(),
                config: anchor.config.clone(),
                consent: anchor.consent.clone(),
                ack_sha256: anchor.sha256.clone(),
                ingress_qpc_ns: "115".into(),
                persisted_qpc_ns: "117".into(),
            }),
        };
        let row = json!({
            "next_generation":"4",
            "readmission":{
                "schema":1,"kind":"native_msi_stop_readmission","stop_generation":"3","next_generation":"4",
                "prior_idle_fence_generation":9,"next_owner_generation":10,"stop_ack_sha256":anchor.sha256,
                "stop_ack_persisted_qpc_ns":"117","prior_terminal_qpc_ns":"140",
                "prior_supervisor_drained_qpc_ns":"160","next_admission_qpc_ns":"170",
            },
        });
        super::primary(&captures, &old, &anchor, &ack, &row)?;
        let mut changed = row.clone();
        changed["readmission"]["prior_release_qpc_ns"] = json!("155");
        assert!(super::primary(&captures, &old, &anchor, &ack, &changed).is_err());
        changed = row.clone();
        changed["next_generation"] = json!("3");
        assert!(super::primary(&captures, &old, &anchor, &ack, &changed).is_err());
        ack.clock.as_mut().unwrap().persisted_qpc_ns = "141".into();
        assert!(super::primary(&captures, &old, &anchor, &ack, &row).is_err());
        Ok(())
    }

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
            readmission_sha256: None,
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
