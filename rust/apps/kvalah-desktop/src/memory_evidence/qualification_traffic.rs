//! Stage a closed three-question traffic qualification from its original native evidence.
use super::{
    CAPTURE_ACCEPTED_RECEIPT, DOCUMENT_LIMIT, capture_owner, provider_transcript,
    read_closed_reference, read_member,
};
use kvalah_memory_lab::{
    campaign_evidence::{Anchors, Scope},
    short_campaign,
    short_pages::Role,
    traffic_evidence::{self, ProbeAnchor},
};
use kvalah_protocol::hash::sha256;
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, ffi::OsString, io, path::Path};

pub(crate) const IDLE_MEMBER: &str = "traffic-idle.json";
pub(crate) const COMPUTE_RELEASE: &str = "traffic-compute-release.json";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TrafficSourcePins {
    launch_sha256: String,
    idle_sha256: String,
    compute_release_sha256: String,
    owner: capture_owner::Anchors,
    quota: crate::ownership::lab_traffic::review::coordinator::Pins,
}

pub(crate) fn source_pins_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [Some(capture), None] = [args.next(), args.next()] else {
        return Err(io::Error::other(
            "expected the native qualification capture",
        ));
    };
    let capture = Directory::open(Path::new(&capture)).map_err(io::Error::other)?;
    let transfer = capture
        .child("transfer-primary", false)
        .map_err(io::Error::other)?;
    let pin = |name| -> io::Result<String> {
        Ok(sha256(&qualification_read(&capture, name, 8192)?).to_string())
    };
    let pins = TrafficSourcePins {
        launch_sha256: pin("LAUNCH-REQUEST.json")?,
        idle_sha256: pin(IDLE_MEMBER)?,
        compute_release_sha256: pin(COMPUTE_RELEASE)?,
        owner: capture_owner::Anchors {
            terminal_sha256: pin("owner-terminal.json")?,
            quiescent_sha256: Some(pin("owner-quiescent.json")?),
            settled_sha256: None,
            release_sha256: None,
        },
        quota: crate::ownership::lab_traffic::review::coordinator::collect_pins(&transfer)?,
    };
    serde_json::to_writer_pretty(io::stdout().lock(), &pins)?;
    println!();
    Ok(())
}

fn qualification_read(directory: &Directory, name: &str, limit: u64) -> io::Result<Vec<u8>> {
    directory
        .read(name, limit)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("native traffic member missing ({name})"),
            )
        })
}

fn qualification_pinned(directory: &Directory, name: &str, pin: &str) -> io::Result<Vec<u8>> {
    let raw = qualification_read(directory, name, 8192)?;
    if sha256(&raw).to_string() != pin {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("native traffic primary digest differs ({name})"),
        ));
    }
    Ok(raw)
}

fn traffic_release(
    capture: &Directory,
    pins: &TrafficSourcePins,
    scope: &Scope,
    probe: &ProbeAnchor,
    accepted: &[u8],
) -> io::Result<(u64, u64, u64)> {
    use kvalah_memory_lab::pilot_score::parse_unique_json;

    let failure = || io::Error::other("native traffic idle, Job release or launch binding differs");
    let launch = qualification_pinned(capture, "LAUNCH-REQUEST.json", &pins.launch_sha256)?;
    let launch = parse_unique_json(&launch)?;
    let accepted = parse_unique_json(accepted)?;
    let binding = &launch["binding"];
    if launch["schema"] != 1
        || launch["event"] != "protected_launch_requested"
        || binding != &accepted["binding"]
        || binding["selection"] != "score-short-cache-v1"
        || binding["generation"] != probe.generation
        || binding["route"] != probe.route
        || binding["desktop"] != scope.desktop
        || launch["supervisor_pid"].as_u64().is_none_or(|pid| pid == 0)
    {
        return Err(failure());
    }
    let owner =
        capture_owner::review(capture, &probe.generation, &pins.launch_sha256, &pins.owner)?;
    let (terminal, quiescent) = owner.terminal_and_drain().ok_or_else(failure)?;
    let compute = qualification_pinned(capture, COMPUTE_RELEASE, &pins.compute_release_sha256)?;
    let compute = parse_unique_json(&compute)?;
    let clock = |value: &Value| {
        value["qpc_ns"].as_str().and_then(|raw| {
            raw.parse::<u64>()
                .ok()
                .filter(|at| *at != 0 && at.to_string() == raw)
        })
    };
    let compute_at = clock(&compute).ok_or_else(failure)?;
    let idle = qualification_pinned(capture, IDLE_MEMBER, &pins.idle_sha256)?;
    let idle = parse_unique_json(&idle)?;
    let at = clock(&idle).ok_or_else(failure)?;
    if !owner.exit_success
        || owner.release().is_some()
        || compute["schema"] != 1
        || compute["generation"] != probe.generation
        || compute["request_sha256"] != pins.launch_sha256
        || compute["root_pid"] != owner.root_pid
        || compute["owner_generation"]
            .as_u64()
            .is_none_or(|value| value == 0)
        || compute_at > terminal
        || idle["schema"] != 1
        || idle["owner_generation"] != compute["owner_generation"]
        || idle["generation"] != probe.generation
        || idle["supervisor_pid"] != launch["supervisor_pid"]
        || idle["request_sha256"] != pins.launch_sha256
        || at < quiescent
    {
        return Err(failure());
    }
    Ok((terminal, at, at))
}

pub(crate) fn stage_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    use crate::ownership::lab_traffic::review::coordinator;
    use serde_json::json;

    let [
        Some(capture),
        Some(output),
        Some(anchors),
        Some(primary_pins),
        Some(authority),
        None,
    ] = [
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
    ]
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected native capture, evidence directory or --derive-witnesses, independent campaign anchors, native traffic pins, and closed reference directory",
        ));
    };
    let open = |path: &OsString| Directory::open(Path::new(path)).map_err(io::Error::other);
    let capture = open(&capture)?;
    let transfer = capture
        .child("transfer-primary", false)
        .map_err(io::Error::other)?;
    let authority = open(&authority)?;
    let mut anchors: Anchors =
        serde_json::from_slice(&read_member(Path::new(&anchors), 128 * 1024)?)?;
    let primary_pins: TrafficSourcePins =
        serde_json::from_slice(&read_member(Path::new(&primary_pins), 8192)?)?;
    let probe = anchors
        .traffic_probe
        .as_ref()
        .ok_or_else(|| io::Error::other("independent traffic anchors missing"))?;
    let mut original = BTreeMap::new();
    let transcripts = [Role::Rog, Role::Mac, Role::S21]
        .into_iter()
        .map(|role| {
            let raw = qualification_read(
                &transfer,
                &format!("{}.ndjson", role.name()),
                DOCUMENT_LIMIT,
            )?;
            let transcript = provider_transcript(&transfer, role, &raw, &anchors)?;
            original.insert(role, raw);
            Ok((role, transcript))
        })
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    let accepted = qualification_read(&capture, CAPTURE_ACCEPTED_RECEIPT, 32768)?;
    let broker_leaf = qualification_read(&transfer, "broker.der", 2048)?;
    let page_seal = qualification_read(&transfer, "page-seal.json", 128 * 1024)?;
    let [first, second, third] =
        [0, 1, 2].map(|index| qualification_read(&transfer, &format!("page-{index}"), 192 * 3072));
    let [first, second, third] = [first?, second?, third?];
    let (terminal_ns, release_ns, idle_observed_ns) =
        traffic_release(&capture, &primary_pins, &anchors.scope, probe, &accepted)?;
    let charges = coordinator::verify(&transfer, &primary_pins.quota, &anchors, &transcripts)?;
    let mut operations = BTreeMap::new();
    let mut receiver_drain_and_settlement = BTreeMap::new();
    for (role, charge) in charges {
        operations.insert(
            format!("short/{}/{}", probe.generation, role.name()),
            json!({"reserved":charge.reserved_bytes,"settled":charge.charged_bytes}),
        );
        receiver_drain_and_settlement.insert(role, charge.drained_and_settled()?);
    }
    let settled = serde_json::to_vec(&json!({
        "owner":null,"fence":null,"budget_pending":null,"traffic":{"operations":operations},
    }))?;
    let timeline = serde_json::to_vec(&traffic_evidence::qualification_timeline(
        &accepted,
        &broker_leaf,
        &page_seal,
        probe,
        &transcripts,
        &traffic_evidence::QualificationClock {
            receiver_drain_and_settlement,
            terminal_ns,
            release_ns,
            idle_observed_ns,
        },
    )?)?;
    let derive_only = output == "--derive-witnesses";
    let derived_pins = json!({
        "settlement_sha256":sha256(&settled).to_string(),
        "timeline_sha256":sha256(&timeline).to_string(),
    });
    if derive_only && let Some(probe) = anchors.traffic_probe.as_mut() {
        probe.settlement_sha256 = sha256(&settled).to_string();
        probe.timeline_sha256 = sha256(&timeline).to_string();
    }
    let reference = short_campaign::frozen_score_reference(&read_closed_reference(&authority)?)?;
    let document = traffic_evidence::stage_qualification(
        traffic_evidence::QualificationSources {
            accepted: &accepted,
            broker_leaf: &broker_leaf,
            page_seal: &page_seal,
            pages: [&first, &second, &third],
            settled: &settled,
            timeline: &timeline,
        },
        &anchors,
        &transcripts,
        &reference,
    )?;
    if derive_only {
        println!(
            "{}",
            json!({"derived":derived_pins,"staged":false,"FULL_RUN_ALLOWED":false})
        );
        return Ok(());
    }
    let evidence = open(&output)?;
    let encoded = serde_json::to_vec_pretty(&document)?;
    for (role, transcript) in &transcripts {
        let name = role.name();
        let source = transfer.child(name, false).map_err(io::Error::other)?;
        let destination = evidence.child(name, true).map_err(io::Error::other)?;
        for id in transcript.read_ids() {
            let bytes = qualification_read(&source, id, 3072)?;
            if bytes.len() != 3072 || sha256(&bytes).to_string() != id {
                return Err(io::Error::other(
                    "verified traffic body changed while staging",
                ));
            }
            keep_qualification_member(&destination, id, &bytes)?;
        }
        keep_qualification_member(&evidence, &format!("{name}.ndjson"), &original[role])?;
    }
    keep_qualification_member(&evidence, "traffic.json", &encoded)?;
    println!(
        "{}",
        serde_json::json!({"written":"traffic.json","sha256":sha256(&encoded).to_string(),"FULL_RUN_ALLOWED":false})
    );
    Ok(())
}

fn keep_qualification_member(directory: &Directory, name: &str, bytes: &[u8]) -> io::Result<()> {
    match directory
        .read(name, DOCUMENT_LIMIT)
        .map_err(io::Error::other)?
    {
        Some(existing) if existing == bytes => Ok(()),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("existing traffic evidence differs ({name})"),
        )),
        None => directory
            .create(name, bytes)
            .or_else(|error| match directory.read(name, DOCUMENT_LIMIT) {
                Ok(Some(existing)) if existing == bytes => Ok(()),
                _ => Err(error),
            })
            .map_err(io::Error::other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvalah_memory_lab::campaign_readiness;

    #[test]
    fn traffic_lifecycle_requires_the_same_released_owner_and_a_later_idle_witness()
    -> io::Result<()> {
        use serde_json::json;

        let home = tempfile::tempdir()?;
        let capture = Directory::open(home.path()).map_err(io::Error::other)?;
        let store = |name, value| -> io::Result<String> {
            let raw = serde_json::to_vec(&value)?;
            capture.create(name, &raw).map_err(io::Error::other)?;
            Ok(sha256(&raw).to_string())
        };
        let scope = Scope {
            commit: "a".repeat(40),
            tree: "b".repeat(40),
            desktop: "c".repeat(64),
            helper: "d".repeat(64),
            protocol: campaign_readiness::PROTOCOL_DOCUMENT.into(),
        };
        let probe = ProbeAnchor {
            generation: "7".into(),
            route: "e".repeat(64),
            broker_pin: String::new(),
            accepted_sha256: String::new(),
            settlement_sha256: String::new(),
            timeline_sha256: String::new(),
            session: String::new(),
            frame_key: String::new(),
        };
        let binding = json!({
            "generation":probe.generation,"desktop":scope.desktop,"route":probe.route,
            "selection":"score-short-cache-v1",
        });
        let launch = store(
            "LAUNCH-REQUEST.json",
            json!({"schema":1,"event":"protected_launch_requested","supervisor_pid":98,"binding":binding}),
        )?;
        let milestone = |stage, exit, time| {
            json!({"schema":1,"stage":stage,"generation":probe.generation,"root_pid":99,
                "request_sha256":launch,"owner_generation":null,"exit_success":exit,"qpc_ns":time})
        };
        let mut idle = json!({"schema":1,"generation":probe.generation,"supervisor_pid":98,
            "request_sha256":launch,"owner_generation":9,"qpc_ns":"140"});
        let idle_pin = store(IDLE_MEMBER, idle.clone())?;
        let compute = json!({"schema":1,"generation":probe.generation,"root_pid":99,
            "request_sha256":launch,"owner_generation":9,"qpc_ns":"90"});
        let compute_pin = store(COMPUTE_RELEASE, compute)?;
        let mut pins: TrafficSourcePins = serde_json::from_value(json!({
            "launch_sha256":launch,"idle_sha256":idle_pin,"compute_release_sha256":compute_pin,
            "owner":{
                "terminal_sha256":store("owner-terminal.json", milestone("terminal", Some(true), "100"))?,
                "quiescent_sha256":store("owner-quiescent.json", milestone("quiescent", None, "110"))?,
            },
            "quota":{"reservation_sha256":"","settlement_sha256":{}},
        }))?;
        let accepted = serde_json::to_vec(&json!({"binding":binding}))?;
        assert_eq!(
            traffic_release(&capture, &pins, &scope, &probe, &accepted)?,
            (100, 140, 140),
        );
        for (field, wrong) in [
            ("supervisor_pid", json!(99)),
            ("owner_generation", json!(10)),
            ("qpc_ns", json!("109")),
            ("generation", json!("8")),
        ] {
            let original = std::mem::replace(&mut idle[field], wrong);
            let raw = serde_json::to_vec(&idle)?;
            capture
                .replace(IDLE_MEMBER, &raw)
                .map_err(io::Error::other)?;
            pins.idle_sha256 = sha256(&raw).to_string();
            assert!(traffic_release(&capture, &pins, &scope, &probe, &accepted).is_err());
            idle[field] = original;
        }
        Ok(())
    }
}
