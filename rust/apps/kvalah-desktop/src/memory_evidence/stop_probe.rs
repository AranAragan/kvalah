//! Offline replay of the historical receiver-readiness cancellation.
use super::{
    CAPTURE_ACCEPTED_RECEIPT, CaptureAnchors, CaptureInspection, DOCUMENT_LIMIT,
    FRAGMENT_RESPONSE_OBSERVATION, capture_owner, inspect_capture, load_capture_request,
    read_member, string_map,
};
use kvalah_memory_lab::{
    campaign_evidence,
    short_pages::{PROTOCOL, Selection},
    stop_evidence,
};
use kvalah_protocol::hash::sha256;
use kvalah_storage::Directory;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io,
    path::Path,
};

const REQUIRED: [&str; 12] = [
    "candidate.json",
    "protected-ready-and-stop.out",
    "protected-ready-and-stop.exit.json",
    "protected-ready-and-stop.err",
    "stop.out",
    "stop.exit.json",
    "replay-denied.exit.json",
    "MSI-APP-CONTAINERS-RETIRED.json",
    "first-stop.out",
    "first-stop.exit.json",
    "first-retired.json",
    "duty-credit.json",
];
const LEDGERS: [&str; 2] = ["ledger-before.json", "ledger-later.json"];
const ROLES: [&str; 2] = ["rog", "mac"];

pub(crate) fn primary_acknowledgements(
    evidence: &Directory,
    documents: &BTreeMap<String, Vec<u8>>,
    anchors: &campaign_evidence::Anchors,
) -> io::Result<()> {
    let expected = anchors
        .stop_acknowledgements
        .as_ref()
        .ok_or_else(|| invalid("independent Stop ACK anchors missing"))?;
    let load = |name: &str| -> io::Result<Value> {
        let raw = documents
            .get(name)
            .ok_or_else(|| invalid(format!("{name} document missing")))?;
        Ok(serde_json::from_slice(raw)?)
    };
    let declared: Vec<stop_evidence::AckAnchor> =
        serde_json::from_value(load("build")?["stop_acknowledgements"].clone())?;
    if &declared != expected {
        return Err(invalid("Stop ACK anchors differ from the admitted build"));
    }
    let missing_clock: Vec<_> = expected
        .iter()
        .filter(|entry| entry.clock_sha256.is_none())
        .map(|entry| entry.phase.as_str())
        .collect();
    if !missing_clock.is_empty() {
        return Err(invalid(format!(
            "primary Stop acknowledgement clock missing for {}",
            missing_clock.join(", ")
        )));
    }
    let document = load("stop")?;
    let primary = evidence
        .child("stop-acks", false)
        .map_err(io::Error::other)?;
    let reviewed = stop_evidence::verify(&document, expected, |file| {
        primary
            .read(file, 8192)
            .map_err(io::Error::other)?
            .ok_or_else(|| invalid(format!("missing primary Stop acknowledgement {file}")))
    })?;
    for phase in [
        "before-owner",
        "before-first-byte",
        "partial-frame",
        "isolated-loading",
        "executing",
    ] {
        let anchor = expected
            .iter()
            .find(|anchor| anchor.phase == phase)
            .ok_or_else(|| invalid(format!("missing original Stop evidence for {phase}")))?;
        let ack = reviewed
            .iter()
            .find(|ack| ack.phase == phase)
            .ok_or_else(|| invalid(format!("missing verified Stop ACK for {phase}")))?;
        let attempt = document["attempts"]
            .as_array()
            .and_then(|rows| rows.iter().find(|attempt| attempt["phase"] == phase))
            .ok_or_else(|| invalid(format!("missing Stop row for {phase}")))?;
        let captures = evidence
            .child("stop-captures", false)
            .map_err(|error| invalid(format!("missing native Stop captures: {error}")))?;
        let capture = captures
            .child(&ack.generation, false)
            .map_err(|error| invalid(format!("missing native capture for {phase}: {error}")))?;
        ensure_no_accepted_receipt(&capture)?;
        let triggered = if phase == "before-owner" {
            owner_wait_phase(&capture, anchors, anchor, ack)?
        } else if matches!(phase, "before-first-byte" | "partial-frame") {
            wire_phase_ms(&capture, anchors, anchor, ack)?
        } else {
            let measured = cuda_phase(&capture, anchors, anchor, ack)?;
            if phase == "executing"
                && (attempt["kernel_at_ms"] != measured.phase_ms
                    || attempt["kernel_done_ms"] != measured.end_witness_ms)
            {
                return Err(invalid(
                    "Stop execution bounds disagree with the original CUDA observations",
                ));
            }
            measured.phase_ms
        };
        if attempt["phase_ms"] != triggered {
            return Err(invalid(format!(
                "Stop trigger time disagrees with the original observation for {phase}"
            )));
        }
        super::readmission::primary(&captures, &capture, anchor, ack, attempt)?;
    }
    Ok(())
}

fn ensure_no_accepted_receipt(capture: &Directory) -> io::Result<()> {
    if capture
        .read(CAPTURE_ACCEPTED_RECEIPT, DOCUMENT_LIMIT)
        .map_err(io::Error::other)?
        .is_some()
    {
        return Err(invalid("Stop capture conflicts with an accepted result"));
    }
    Ok(())
}

fn cuda_phase(
    directory: &Directory,
    scope: &campaign_evidence::Anchors,
    anchor: &stop_evidence::AckAnchor,
    ack: &stop_evidence::ReviewedAck,
) -> io::Result<stop_evidence::CudaTrigger> {
    let expected = anchor.cuda.as_ref().ok_or_else(|| {
        invalid(format!(
            "independent CUDA Stop anchors missing for {}",
            ack.phase
        ))
    })?;
    let anchors = CaptureAnchors {
        request_sha256: expected.request_sha256.clone(),
        supervisor_sha256: Some(expected.supervisor_sha256.clone()),
        accepted_sha256: None,
        phone_launch: None,
        owner_stages: None,
        transfer_admission_sha256: None,
        transfer_release_sha256: None,
    };
    let captured = short_phase_capture(directory, scope, anchor, ack, &anchors)?;
    require(
        captured.protected_cuda_spawn_observed == Some(true),
        "CUDA Stop requires the observed protected scoring process",
    )?;
    let diagnostic = checked_diagnostics(directory, &captured)?;
    stop_evidence::verify_cuda_phase(&diagnostic, expected, ack)
}

fn short_phase_capture(
    directory: &Directory,
    scope: &campaign_evidence::Anchors,
    anchor: &stop_evidence::AckAnchor,
    ack: &stop_evidence::ReviewedAck,
    anchors: &CaptureAnchors,
) -> io::Result<CaptureInspection> {
    let request = load_capture_request(directory, &anchors.request_sha256)?;
    let binding = &request["binding"];
    let selection = Selection::ScoreShort;
    require(
        binding["selection"] == serde_json::to_value(selection)?
            && binding["generation"] == ack.generation
            && binding["config"] == anchor.config
            && binding["consent"] == anchor.consent
            && binding["desktop"] == scope.scope.desktop
            && binding["protocol"] == PROTOCOL
            && binding["input"] == selection.input(),
        "Stop capture differs from the candidate or original short grant",
    )?;
    let captured = inspect_capture(directory, anchors, None)?;
    require(
        captured.local_job_empty == Some(true) && captured.supervisor_success == Some(false),
        "Stop requires a failed protected Job and verified drain",
    )?;
    Ok(captured)
}

pub(super) fn checked_diagnostics(
    directory: &Directory,
    captured: &CaptureInspection,
) -> io::Result<Vec<u8>> {
    let diagnostic = directory
        .read("NATIVE-DIAGNOSTICS.log", DOCUMENT_LIMIT)
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("original Stop diagnostics missing"))?;
    require(
        captured.diagnostics_sha256.as_deref() == Some(sha256(&diagnostic).to_string().as_str()),
        "Stop diagnostics changed after verification",
    )?;
    Ok(diagnostic)
}

fn owner_wait_phase(
    directory: &Directory,
    scope: &campaign_evidence::Anchors,
    anchor: &stop_evidence::AckAnchor,
    ack: &stop_evidence::ReviewedAck,
) -> io::Result<u64> {
    let expected = anchor
        .owner_wait
        .as_ref()
        .ok_or_else(|| invalid("independent before-owner wait anchors missing"))?;
    let pins = CaptureAnchors {
        request_sha256: expected.request_sha256.clone(),
        supervisor_sha256: Some(expected.supervisor_sha256.clone()),
        accepted_sha256: None,
        phone_launch: None,
        owner_stages: None,
        transfer_admission_sha256: None,
        transfer_release_sha256: None,
    };
    let captured = short_phase_capture(directory, scope, anchor, ack, &pins)?;
    Ok(observed_owner_wait(directory, &captured, anchor, ack)?.phase_ms)
}

pub(super) struct BeforeOwnerWait {
    phase_ms: u64,
    pub(super) idle_fence: u64,
    pub(super) terminal: u64,
    pub(super) drained: u64,
}

pub(super) fn observed_owner_wait(
    directory: &Directory,
    captured: &CaptureInspection,
    anchor: &stop_evidence::AckAnchor,
    ack: &stop_evidence::ReviewedAck,
) -> io::Result<BeforeOwnerWait> {
    let expected = anchor
        .owner_wait
        .as_ref()
        .ok_or_else(|| invalid("independent before-owner wait anchors missing"))?;
    require(
        captured.request_sha256 == expected.request_sha256
            && captured.supervisor_sha256.as_deref() == Some(&expected.supervisor_sha256)
            && captured.generation == ack.generation
            && captured.protected_work_started == Some(false)
            && captured.protected_cuda_spawn_observed == Some(false)
            && captured.local_job_empty == Some(true)
            && captured.supervisor_success == Some(false)
            && captured.transfer_admission.is_none(),
        "before-owner Stop conflicts with observed product dispatch",
    )?;
    let owner = capture_owner::review(
        directory,
        &ack.generation,
        &expected.request_sha256,
        &capture_owner::Anchors {
            terminal_sha256: expected.terminal_sha256.clone(),
            quiescent_sha256: Some(expected.quiescent_sha256.clone()),
            settled_sha256: None,
            release_sha256: None,
        },
    )?;
    let (terminal, drained) = owner
        .terminal_and_drain()
        .filter(|_| owner.root_pid == expected.pid && !owner.exit_success)
        .ok_or_else(|| invalid("before-owner Stop lacks the matching failed process and drain"))?;
    let (phase_ms, idle_fence) = verify_owner_wait(
        &checked_diagnostics(directory, captured)?,
        anchor,
        ack,
        expected.pid,
        terminal,
    )?;
    Ok(BeforeOwnerWait {
        phase_ms,
        idle_fence,
        terminal,
        drained,
    })
}

fn verify_owner_wait(
    diagnostics: &[u8],
    anchor: &stop_evidence::AckAnchor,
    ack: &stop_evidence::ReviewedAck,
    pid: u32,
    terminal_qpc: u64,
) -> io::Result<(u64, u64)> {
    let mut markers = Vec::with_capacity(2);
    for line in diagnostics.split_inclusive(|&byte| byte == b'\n') {
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let name = event["event"].as_str();
        if !matches!(
            name,
            Some("mt013-before-owner-waiting" | "mt013-before-owner-wait-ended")
        ) {
            continue;
        }
        if !line.ends_with(b"\n")
            || event["generation"] != ack.generation
            || event["config"] != anchor.config
            || event["consent"] != anchor.consent
            || pid == 0
            || event["pid"] != pid
            || event["fence_generation"].as_u64().is_none()
            || markers.len() == 2
        {
            return Err(invalid(
                "before-owner Stop has a foreign, incomplete or repeated wait milestone",
            ));
        }
        markers.push(event);
    }
    let [entry, end] = markers.as_slice() else {
        return Err(invalid(
            "before-owner Stop needs both observed wait milestones",
        ));
    };
    let stamp = |event: &Value| {
        event["qpc_ns"].as_str().and_then(|raw| {
            raw.parse::<u64>()
                .ok()
                .filter(|value| *value > 0 && value.to_string() == raw)
        })
    };
    let entry_to_end = stamp(entry).zip(stamp(end));
    let ingress = ack
        .clock
        .as_ref()
        .and_then(|record| record.ingress_qpc_ns.parse::<u64>().ok());
    let start_ms = entry["boot_ms"]
        .as_u64()
        .ok_or_else(|| invalid("before-owner wait lacks its original supervisor clock"))?;
    require(
        entry["event"] == "mt013-before-owner-waiting"
            && end["event"] == "mt013-before-owner-wait-ended"
            && entry["fence_generation"] == end["fence_generation"]
            && end["ownership_unchanged"] == true
            && end["revocation_observed"] == true
            && end["consumed"] == false
            && entry_to_end
                .zip(ingress)
                .is_some_and(|((from, to), stop)| from < stop && stop < to && to <= terminal_qpc)
            && start_ms <= ack.ingress_ms
            && end["boot_ms"]
                .as_u64()
                .is_some_and(|end_ms| ack.ingress_ms <= end_ms),
        "Stop was outside the actual pre-owner Governor wait or ownership changed",
    )?;
    let idle_fence = entry["fence_generation"]
        .as_u64()
        .ok_or_else(|| invalid("before-owner wait lacks its original idle fence"))?;
    Ok((start_ms, idle_fence))
}

fn wire_phase_ms(
    directory: &Directory,
    scope: &campaign_evidence::Anchors,
    anchor: &stop_evidence::AckAnchor,
    ack: &stop_evidence::ReviewedAck,
) -> io::Result<u64> {
    let expected = anchor.receiver.as_ref().ok_or_else(|| {
        invalid(format!(
            "independent Stop receiver anchors missing for {}",
            ack.phase
        ))
    })?;
    let anchors = CaptureAnchors {
        request_sha256: expected.request_sha256.clone(),
        supervisor_sha256: Some(expected.supervisor_sha256.clone()),
        accepted_sha256: None,
        phone_launch: None,
        owner_stages: None,
        transfer_admission_sha256: None,
        transfer_release_sha256: None,
    };
    let request = load_capture_request(directory, &anchors.request_sha256)?;
    let binding = &request["binding"];
    let selection: Selection = serde_json::from_value(binding["selection"].clone())?;
    let role = expected.provider.name();
    let peer = scope
        .partner_pins
        .get(role)
        .ok_or_else(|| invalid("Stop receiver is not a bound provider"))?;
    require(
        !selection.is_campaign()
            && binding["generation"] == ack.generation
            && binding["config"] == anchor.config
            && binding["consent"] == anchor.consent
            && binding["desktop"] == scope.scope.desktop
            && binding["protocol"] == PROTOCOL
            && binding["input"] == selection.input()
            && binding["peers"][role] == *peer,
        "wire Stop capture differs from the candidate, route or original grant",
    )?;
    let captured = inspect_capture(directory, &anchors, None)?;
    require(
        captured.local_job_empty == Some(true)
            && captured.supervisor_success == Some(false)
            && captured.protected_cuda_spawn_observed == Some(false)
            && !captured.fragment_responses_incomplete,
        "wire Stop needs a complete failed capture before CUDA launch",
    )?;
    captured
        .fragment_responses
        .get(&expected.run)
        .ok_or_else(|| invalid("wire Stop receiver run missing in native diagnostics"))?
        .stop_phase_ms(expected, ack)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Anchors {
    commit: String,
    tree: String,
    generation: String,
    prior_generation: String,
    #[serde(deserialize_with = "string_map")]
    files: BTreeMap<String, String>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn require(ok: bool, reason: &'static str) -> io::Result<()> {
    if ok { Ok(()) } else { Err(invalid(reason)) }
}

fn generation(value: &str) -> bool {
    value
        .parse::<u64>()
        .is_ok_and(|number| number > 0 && number.to_string() == value)
}

fn git_id(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

struct Sources(BTreeMap<String, Vec<u8>>);
impl Sources {
    fn verify(directory: &Directory, anchors: &Anchors) -> io::Result<Self> {
        let files = &anchors.files;
        let with_ledger = LEDGERS.iter().all(|name| files.contains_key(*name));
        require(
            REQUIRED.iter().all(|name| files.contains_key(*name))
                && files.len() == REQUIRED.len() + usize::from(with_ledger) * LEDGERS.len(),
            "archived Stop source inventory is incomplete or ambiguous",
        )?;
        let mut raw = BTreeMap::new();
        for name in REQUIRED
            .iter()
            .chain(LEDGERS.iter().filter(|_| with_ledger))
        {
            let bytes = directory
                .read(name, 1024 * 1024)
                .map_err(io::Error::other)?
                .ok_or_else(|| invalid(format!("archived Stop source missing ({name})")))?;
            if files.get(*name) != Some(&sha256(&bytes).to_string()) {
                return Err(invalid(format!("archived Stop source changed ({name})")));
            }
            raw.insert((*name).to_owned(), bytes);
        }
        Ok(Self(raw))
    }

    fn bytes(&self, name: &str) -> io::Result<&[u8]> {
        self.0
            .get(name)
            .map(Vec::as_slice)
            .ok_or_else(|| invalid("unanchored Stop source"))
    }

    fn json(&self, name: &str) -> io::Result<Value> {
        serde_json::from_slice(self.bytes(name)?).map_err(io::Error::other)
    }

    fn exit(&self, name: &str, expected: i32) -> io::Result<()> {
        if self.json(name)?["exit"] != expected {
            return Err(invalid(format!("archived command exit differs ({name})")));
        }
        Ok(())
    }
}

fn ack(ack: &Value, generation: &str, phase: &str) -> io::Result<()> {
    require(
        ack["generation"] == generation
            && ack["observed"] == phase
            && ack["already_requested"] == false,
        "archived Stop acknowledgement has another generation or stage",
    )
}

fn retired(value: &Value) -> io::Result<()> {
    let rows = value
        .as_array()
        .ok_or_else(|| invalid("archived retirement record is missing"))?;
    let mut roles = BTreeSet::new();
    for row in rows {
        let role = row["role"]
            .as_str()
            .ok_or_else(|| invalid("archived retirement role is missing"))?;
        require(
            roles.insert(role) && row["retired"] == true && row["folder_absent"] == true,
            "archived package retirement is incomplete or repeated",
        )?;
    }
    require(
        roles == BTreeSet::from(["broker", "cuda", "mac", "rog"]),
        "archived package retirement roster differs",
    )
}

fn transfers(log: &[u8], generation: &str) -> io::Result<BTreeMap<String, u64>> {
    let text = std::str::from_utf8(log).map_err(io::Error::other)?;
    let mut pending = None;
    let mut readiness = false;
    let mut run = None;
    let mut completed = BTreeMap::new();
    let mut pids = BTreeSet::new();
    for line in text
        .lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with('{'))
    {
        let event: Value = serde_json::from_str(line)?;
        require(
            ![
                "fragment_tcp_attempt",
                "fragment_tcp_connected",
                "fragment_tcp_failed",
                "fragment_response_progress",
                "fragment_read",
                "paired",
            ]
            .iter()
            .any(|key| event.get(key).is_some())
                && !matches!(
                    event["event"].as_str(),
                    Some(FRAGMENT_RESPONSE_OBSERVATION | "mt013-cuda-supervisor-spawned")
                ),
            "transport or CUDA started in the archived receiver-readiness probe",
        )?;
        if event["appcontainer_launch"] == true {
            let pid = event["pid"]
                .as_u64()
                .filter(|pid| *pid > 0)
                .ok_or_else(|| invalid("archived helper identity missing"))?;
            require(
                pending.is_none()
                    && pids.insert(pid)
                    && event["action"] == "pull-isolated-fragment"
                    && event["capabilities"] == 0
                    && event["handles"] == 3
                    && event["job_member_count"] == 1
                    && event["no_child_process_creation"] == true,
                "archived helper launch is unconfirmed or repeated",
            )?;
            pending = Some(pid);
        } else if event["fragment_receiver_ready"] == true {
            let active = event["run"]
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| invalid("archived helper run missing"))?;
            require(
                pending.is_some()
                    && pending == event["pid"].as_u64()
                    && run.is_none()
                    && event["denials"].as_array().is_some_and(|denials| {
                        denials.len() == 4
                            && denials
                                .iter()
                                .all(|row| row["source"] == "win32" && row["code"] == 5)
                    }),
                "archived isolated receiver readiness differs from its launch",
            )?;
            run = Some(active.to_owned());
        } else if event["fragment_ready_to_connect"] == true {
            require(
                run.as_deref().is_some_and(|active| event["run"] == active) && !readiness,
                "archived pre-connection witness is duplicated or belongs to another receiver",
            )?;
            readiness = true;
        } else if let Some(role) = event["short_transfer"].as_str() {
            let reserved = event["reserved"]
                .as_u64()
                .filter(|bytes| *bytes > 0)
                .ok_or_else(|| invalid("archived reservation is missing"))?;
            require(
                readiness
                    && pending.is_some()
                    && run.as_deref().is_some_and(|active| event["run"] == active)
                    && event["generation"] == generation
                    && ROLES.contains(&role)
                    && event["rx"] == 0
                    && event["tx"] == 0
                    && event["tree_empty"] == true
                    && event["settled"] == true
                    && completed.insert(role.to_owned(), reserved).is_none(),
                "archived receiver settlement or Job drain is unconfirmed",
            )?;
            readiness = false;
            pending = None;
            run = None;
        } else {
            return Err(invalid(
                "unrecognized structured event in archived Stop diagnostics",
            ));
        }
    }
    require(
        pending.is_none() && completed.len() == ROLES.len(),
        "archived receiver readiness and cleanup are incomplete",
    )?;
    Ok(completed)
}

fn check_ledgers(
    sources: &Sources,
    generation: &str,
    transfers: &BTreeMap<String, u64>,
) -> io::Result<Option<Value>> {
    if !sources.0.contains_key(LEDGERS[0]) {
        return Ok(None);
    }
    let before = sources.json(LEDGERS[0])?;
    let later = sources.json(LEDGERS[1])?;
    let prefix = format!("short/{generation}/");
    let earlier_entries = before["traffic"]["operations"]
        .as_object()
        .ok_or_else(|| invalid("archived prior ledger is missing"))?;
    let later_entries = later["traffic"]["operations"]
        .as_object()
        .ok_or_else(|| invalid("archived later ledger is missing"))?;
    require(
        before["traffic"]["day"].as_u64().is_some_and(|day| day > 0)
            && before["traffic"]["day"] == later["traffic"]["day"]
            && !earlier_entries.keys().any(|key| key.starts_with(&prefix))
            && earlier_entries
                .iter()
                .all(|(key, charge)| later_entries.get(key) == Some(charge))
            && later_entries
                .keys()
                .filter(|key| key.starts_with(&prefix))
                .count()
                == transfers.len()
            && transfers.iter().all(|(role, bytes)| {
                later_entries
                    .get(&format!("{prefix}{role}"))
                    .is_some_and(|value| value["reserved"] == *bytes && value["settled"] == 0)
            }),
        "archived prior ledger or zero-wire settlement differs",
    )?;
    Ok(Some(json!({
        "local_day": later["traffic"]["day"],
        "actual_charged_bytes": 0,
        "prior_settlements_preserved": true,
        "other_later_entries": later_entries.len() - earlier_entries.len() - transfers.len(),
    })))
}

fn review(sources: &Sources, anchors: &Anchors) -> io::Result<Value> {
    let candidate = sources.json("candidate.json")?;
    require(
        git_id(&anchors.commit)
            && candidate["sha"] == anchors.commit
            && git_id(&anchors.tree)
            && candidate["tree"] == anchors.tree
            && generation(&anchors.generation)
            && generation(&anchors.prior_generation)
            && anchors.generation != anchors.prior_generation,
        "archived Stop candidate or generation differs from its external anchors",
    )?;
    let state = sources.json("protected-ready-and-stop.out")?;
    require(
        state["generation"] == anchors.generation
            && state["network_opened"] == false
            && state["short_receiver_stop"] == true,
        "archived result is not a completed receiver-readiness probe",
    )?;
    sources.exit("protected-ready-and-stop.exit.json", 0)?;
    sources.exit("replay-denied.exit.json", 1)?;
    sources.exit("stop.exit.json", 0)?;
    sources.exit("first-stop.exit.json", 0)?;
    let prepared = sources.json("stop.out")?;
    let first = sources.json("first-stop.out")?;
    ack(&prepared, &anchors.generation, "page-preparation")?;
    ack(&first, &anchors.prior_generation, "before-dispatch")?;
    retired(&sources.json("MSI-APP-CONTAINERS-RETIRED.json")?)?;
    retired(&sources.json("first-retired.json")?)?;
    let credit = sources.json("duty-credit.json")?;
    require(
        credit["before"].as_u64().is_some_and(|debt| debt > 0)
            && credit["after"] == 0
            && credit["real_observed_idle"] == true
            && credit["no_network_reservation"] == true,
        "archived idle credit is incomplete",
    )?;
    let transfers = transfers(
        sources.bytes("protected-ready-and-stop.err")?,
        &anchors.generation,
    )?;
    let ledger = check_ledgers(sources, &anchors.generation, &transfers)?;
    let total = transfers
        .values()
        .try_fold(0_u64, |sum, &bytes| sum.checked_add(bytes))
        .ok_or_else(|| invalid("archived reservation sum overflow"))?;
    Ok(json!({
        "kind": "archived_receiver_stop_before_connect",
        "commit": anchors.commit, "tree": anchors.tree,
        "generation": anchors.generation, "prior_generation": anchors.prior_generation,
        "first_stop_ack": first, "prepared_stop_ack": prepared,
        "ready_receivers": transfers.len(), "product_tcp": 0, "tls_bytes": 0, "cuda_dispatch": 0,
        "replay_denied": true, "credit": credit, "total_reserved_bytes": total,
        "released_receiver_jobs_and_packages": true, "ledger_confirmation": ledger,
        "before_first_byte_verified": false,
        "scope": "archived_probe",
        "source_sha256": anchors.files,
    }))
}

pub(crate) fn cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [Some(directory), Some(anchor_path), None] = [args.next(), args.next(), args.next()] else {
        return Err(invalid(
            "expected archived Stop sources and independent digest anchors",
        ));
    };
    let anchors: Anchors =
        serde_json::from_slice(&read_member(Path::new(&anchor_path), 16 * 1024)?)?;
    let directory = Directory::open(Path::new(&directory)).map_err(io::Error::other)?;
    let sources = Sources::verify(&directory, &anchors)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &review(&sources, &anchors)?)?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn before_owner_stop_requires_a_real_wait_and_unchanged_fence() -> io::Result<()> {
        let anchor = stop_evidence::AckAnchor {
            phase: "before-owner".into(),
            generation: "3".into(),
            config: "1".repeat(64),
            consent: "2".repeat(64),
            sha256: "3".repeat(64),
            clock_sha256: Some("4".repeat(64)),
            receiver: None,
            cuda: None,
            owner_wait: None,
            readmission_sha256: None,
        };
        let ack = stop_evidence::ReviewedAck {
            phase: anchor.phase.clone(),
            generation: anchor.generation.clone(),
            sha256: anchor.sha256.clone(),
            ingress_ms: 51,
            ack_ms: 52,
            clock: Some(stop_evidence::AckClock {
                schema: 1,
                clock: stop_evidence::ACK_CLOCK.into(),
                generation: anchor.generation.clone(),
                config: anchor.config.clone(),
                consent: anchor.consent.clone(),
                ack_sha256: anchor.sha256.clone(),
                ingress_qpc_ns: "115".into(),
                persisted_qpc_ns: "117".into(),
            }),
        };
        let entry = json!({"event":"mt013-before-owner-waiting","generation":anchor.generation,
            "config":anchor.config,"consent":anchor.consent,"pid":7,"fence_generation":11,"boot_ms":50,"qpc_ns":"100"});
        let mut end = entry.clone();
        end["event"] = json!("mt013-before-owner-wait-ended");
        end["boot_ms"] = json!(55);
        end["qpc_ns"] = json!("130");
        end["ownership_unchanged"] = json!(true);
        end["revocation_observed"] = json!(true);
        end["consumed"] = json!(false);
        let review = |entry: &Value, end: &Value, terminal| {
            let raw = format!("{entry}\n{end}\n");
            verify_owner_wait(raw.as_bytes(), &anchor, &ack, 7, terminal)
        };
        assert_eq!(review(&entry, &end, 140)?, (50, 11));
        assert!(review(&entry, &end, 129).is_err());
        for (field, value) in [
            ("fence_generation", json!(12)),
            ("revocation_observed", json!(false)),
            ("consumed", json!(true)),
            ("qpc_ns", json!("105")),
            ("generation", json!("4")),
        ] {
            let mut wrong = end.clone();
            wrong[field] = value;
            assert!(review(&entry, &wrong, 140).is_err(), "{field}");
        }
        let mut passive = entry;
        passive["event"] = json!("mt01_idle_duty_started");
        assert!(review(&passive, &end, 140).is_err());
        Ok(())
    }

    fn rows() -> Vec<Value> {
        let mut rows = Vec::new();
        for (pid, role) in [(1001, "rog"), (1002, "mac")] {
            rows.extend([
                json!({"appcontainer_launch":true,"pid":pid,"action":"pull-isolated-fragment",
                       "capabilities":0,"handles":3,"job_member_count":1,
                       "no_child_process_creation":true}),
                json!({"fragment_receiver_ready":true,"pid":pid,"run":role,
                       "denials":vec![json!({"source":"win32","code":5});4]}),
                json!({"fragment_ready_to_connect":true,"run":role}),
                json!({"short_transfer":role,"run":role,"generation":"17","reserved":42,
                       "rx":0,"tx":0,"tree_empty":true,"settled":true}),
            ]);
        }
        rows
    }

    fn log(rows: &[Value]) -> String {
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    #[test]
    fn wire_stop_replays_both_measured_phases_and_rejects_relabelled_captures() -> io::Result<()> {
        use kvalah_memory_lab::short_pages::Role;

        let temp = tempfile::tempdir()?;
        let directory = Directory::open(temp.path()).map_err(io::Error::other)?;
        let desktop = "c".repeat(64);
        let peer = "e".repeat(64);
        let scope: campaign_evidence::Anchors = serde_json::from_value(json!({
            "commit":"a".repeat(40),"tree":"b".repeat(40),"desktop":desktop,"helper":"d".repeat(64),
            "protocol":kvalah_memory_lab::campaign_readiness::PROTOCOL_DOCUMENT,
            "apk":"1".repeat(64),"androidNative":"2".repeat(64),"cargoLock":"3".repeat(64),
            "peerBinaries":{},"partnerPins":{"rog":peer},
        }))?;
        let selection = Selection::ScoreShort;
        let config = "4".repeat(64);
        let consent = "5".repeat(64);
        let write = |name: &str, raw: &[u8]| directory.replace(name, raw).map_err(io::Error::other);
        let request = serde_json::to_vec(&json!({
            "event":"protected_launch_requested",
            "binding":{"generation":"17","config":config,"consent":consent,"desktop":desktop,
                       "protocol":PROTOCOL,"selection":selection,"input":selection.input(),
                       "peers":{"rog":peer}},
        }))?;
        write("LAUNCH-REQUEST.json", &request)?;
        write("NATIVE-FRAMES.ndjson", b"")?;
        let mut anchor = stop_evidence::AckAnchor {
            phase: "before-first-byte".into(),
            generation: "17".into(),
            config,
            consent,
            sha256: "6".repeat(64),
            clock_sha256: Some("7".repeat(64)),
            receiver: None,
            cuda: None,
            owner_wait: None,
            readmission_sha256: None,
        };
        let mut ack = stop_evidence::ReviewedAck {
            phase: anchor.phase.clone(),
            generation: anchor.generation.clone(),
            sha256: anchor.sha256.clone(),
            ingress_ms: 105,
            ack_ms: 106,
            clock: Some(stop_evidence::AckClock {
                schema: 1,
                clock: stop_evidence::ACK_CLOCK.into(),
                generation: anchor.generation.clone(),
                config: anchor.config.clone(),
                consent: anchor.consent.clone(),
                ack_sha256: anchor.sha256.clone(),
                ingress_qpc_ns: "500".into(),
                persisted_qpc_ns: "520".into(),
            }),
        };
        let mark = |event, bytes, at, boot| {
            json!({
                "event":FRAGMENT_RESPONSE_OBSERVATION,"generation":"17","provider":"rog",
                "run":"receive-17","supervisor_received_qpc_ns":at + 5,"boot_ms":boot,
                "observation":{"run":"receive-17","generation":"17","pid":27,"sequence":0,
                    "fragment_response_progress":event,"application_bytes":bytes,"qpc_ns":at},
            })
        };
        let seal = |marks: &[Value], success| -> io::Result<stop_evidence::ReceiverAnchor> {
            let diagnostic = format!("{}\n", log(marks));
            write("NATIVE-DIAGNOSTICS.log", diagnostic.as_bytes())?;
            let supervisor = serde_json::to_vec(&json!({
                "event":"protected_supervisor_observation","generation":"17",
                "observation":{"success":success,"job_empty":true,
                    "signed_frames":{"bytes":0,"sha256":sha256(b"").to_string()},
                    "diagnostics":{"bytes":diagnostic.len(),"sha256":sha256(diagnostic.as_bytes()).to_string()},
                },
            }))?;
            write("SUPERVISOR.json", &supervisor)?;
            Ok(stop_evidence::ReceiverAnchor {
                provider: Role::Rog,
                run: "receive-17".into(),
                pid: 27,
                request_sha256: sha256(&request).to_string(),
                supervisor_sha256: sha256(&supervisor).to_string(),
            })
        };
        let flushed = mark("authenticated_request_flushed", 0, 150_u64, 101);
        let early = [flushed.clone(), mark("reply_head_interrupted", 0, 550, 107)];
        anchor.receiver = Some(seal(&early, false)?);
        assert_eq!(wire_phase_ms(&directory, &scope, &anchor, &ack)?, 101);

        let partial = [
            flushed,
            mark("reply_head_read", 2, 250, 102),
            mark("first_body_read", 384, 350, 103),
            mark("reply_body_interrupted", 512, 550, 107),
        ];
        anchor.phase = "partial-frame".into();
        ack.phase.clone_from(&anchor.phase);
        anchor.receiver = Some(seal(&partial, false)?);
        assert_eq!(wire_phase_ms(&directory, &scope, &anchor, &ack)?, 103);
        anchor.receiver.as_mut().unwrap().pid += 1;
        assert!(wire_phase_ms(&directory, &scope, &anchor, &ack).is_err());

        for (last, success) in [
            (mark("reply_frame_complete", 3072, 550, 107), false),
            (mark("reply_body_interrupted", 512, 450, 104), false),
            (mark("reply_body_interrupted", 256, 550, 107), false),
            (mark("reply_body_interrupted", 512, 550, 107), true),
        ] {
            let mut changed = partial.clone();
            changed[3] = last;
            anchor.receiver = Some(seal(&changed, success)?);
            assert!(wire_phase_ms(&directory, &scope, &anchor, &ack).is_err());
        }
        anchor.receiver = Some(seal(&partial, false)?);
        write("NATIVE-DIAGNOSTICS.log", b"")?;
        assert!(wire_phase_ms(&directory, &scope, &anchor, &ack).is_err());
        Ok(())
    }

    #[test]
    fn requires_ordered_readiness_and_empty_job_before_zero_wire_settlement() -> io::Result<()> {
        let valid = rows();
        assert_eq!(transfers(log(&valid).as_bytes(), "17")?.len(), 2);
        for (index, fields) in [
            (1, json!({"pid":1002})),
            (2, json!({"run":"mac"})),
            (3, json!({"generation":"18"})),
            (3, json!({"tree_empty":false})),
            (3, json!({"rx":1})),
        ] {
            let mut changed = valid.clone();
            let row = changed[index].as_object_mut().unwrap();
            row.extend(fields.as_object().unwrap().clone());
            assert!(transfers(log(&changed).as_bytes(), "17").is_err());
        }
        let mut tcp = valid.clone();
        tcp.insert(3, json!({"fragment_tcp_attempt":1,"generation":"17"}));
        assert!(transfers(log(&tcp).as_bytes(), "17").is_err());
        let mut reordered = valid.clone();
        reordered.swap(2, 3);
        assert!(transfers(log(&reordered).as_bytes(), "17").is_err());
        assert!(transfers(log(&valid[..7]).as_bytes(), "17").is_err());
        Ok(())
    }

    #[test]
    fn preconnect_rejects_a_conflicting_native_transport_event() -> io::Result<()> {
        let valid = rows();
        let response = json!({
            "event":"mt013-fragment-response-observation", "generation":"17", "run":valid[3]["run"],
            "observation":{"fragment_response_progress":"authenticated_request_flushed"},
        });
        let shaped = format!("{}\r\n  {response}\r\n", log(&valid));
        assert!(transfers(shaped.as_bytes(), "17").is_err());
        for fields in [
            response,
            json!({"fragment_tcp_failed":true}),
            json!({"paired":"pin"}),
        ] {
            let mut conflict = valid.clone();
            conflict[3]
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            assert!(transfers(log(&conflict).as_bytes(), "17").is_err());
        }
        Ok(())
    }
}
