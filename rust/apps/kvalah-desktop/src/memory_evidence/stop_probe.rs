//! Offline replay of the historical receiver-readiness cancellation.
use super::{FRAGMENT_RESPONSE_OBSERVATION, read_member, string_map};
use kvalah_memory_lab::{campaign_evidence, stop_evidence};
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
    stop_evidence::verify(&document, expected, |file| {
        primary
            .read(file, 8192)
            .map_err(io::Error::other)?
            .ok_or_else(|| invalid(format!("missing primary Stop acknowledgement {file}")))
    })?;
    Ok(())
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
