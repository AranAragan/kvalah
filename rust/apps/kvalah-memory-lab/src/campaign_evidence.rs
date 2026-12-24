//! Read-only semantic review of the registered campaign documents.
use crate::{
    campaign_readiness::{PROTOCOL_DOCUMENT, SOURCES},
    hash, hex,
    pilot_score::parse_unique_json,
    ui_evidence,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const PEERS: [&str; 3] = ["rog", "mac", "s21"];
use crate::archived_quality::{QualityAnchor, TARGET};
const MT_COMPATIBILITY_PARENT: &str = crate::git_ancestry::MT_BASE.0;
const NATIVE_COMPATIBILITY_PARENT: &str = crate::git_ancestry::NATIVE_BASE.0;
const DENIALS: [&str; 4] = [
    "full_source",
    "alternate_path",
    "unrelated_file",
    "wrong_fragment",
];
pub(crate) const STOP_PHASES: [&str; 5] = [
    "before-owner",
    "before-first-byte",
    "partial-frame",
    "isolated-loading",
    "executing",
];
const QUOTA_EVENTS: [&str; 5] = [
    "forward-roll",
    "backward-day",
    "restart",
    "lot-rejected",
    "duplicate-receipt",
];

pub(crate) use crate::ci_topology::EXPECTED_JOBS;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Scope {
    pub commit: String,
    pub tree: String,
    pub desktop: String,
    pub helper: String,
    pub protocol: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Anchors {
    #[serde(flatten)]
    pub scope: Scope,
    pub apk: String,
    pub android_native: String,
    pub cargo_lock: String,
    pub peer_binaries: BTreeMap<String, String>,
    pub partner_pins: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traffic_probe: Option<crate::traffic_evidence::ProbeAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_probe: Option<crate::isolation_chain::IsolationAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_work: Option<ui_evidence::work::WorkAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_acknowledgements: Option<Vec<crate::stop_evidence::AckAnchor>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_probe: Option<QualityAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility_fragment_sha256: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Missing,
    Invalid,
    SummaryVerified,
}

#[derive(Debug, Serialize)]
pub struct DocumentCheck {
    pub source: &'static str,
    pub status: Status,
    pub sha256: Option<String>,
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct Inspection {
    pub scope: Scope,
    pub sources: Vec<DocumentCheck>,
    pub verified_summaries: usize,
    pub required_summaries: usize,
}

type Check = Result<(), String>;

fn ensure(predicate: bool, reason: &'static str) -> Check {
    if predicate {
        Ok(())
    } else {
        Err(reason.into())
    }
}

fn hex_width(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn digest(value: &Value) -> bool {
    value.as_str().is_some_and(|s| hex_width(s, 64))
}

fn count(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| *n <= 9_007_199_254_740_991)
}

fn positive(value: &Value) -> bool {
    count(value).is_some_and(|n| n > 0)
}

fn generation(value: &Value) -> Option<u64> {
    value.as_str().and_then(|s| {
        s.parse::<u64>()
            .ok()
            .filter(|n| *n > 0 && n.to_string() == s)
    })
}

fn order(values: &[&Value]) -> bool {
    let values: Vec<_> = values.iter().filter_map(|value| count(value)).collect();
    values.len() >= 2 && values.windows(2).all(|pair| pair[0] <= pair[1])
}

fn all_times(values: &[&Value]) -> bool {
    values.iter().all(|value| count(value).is_some()) && order(values)
}

fn scoped(value: &Value, anchors: &Anchors) -> Check {
    let actual: Scope = serde_json::from_value(value["scope"].clone())
        .map_err(|_| "missing or malformed document scope")?;
    ensure(
        actual == anchors.scope,
        "document scope differs from independent anchors",
    )
}

fn peer_pins_valid(values: &BTreeMap<String, String>) -> bool {
    values.len() == PEERS.len()
        && values.keys().map(String::as_str).collect::<BTreeSet<_>>() == PEERS.into_iter().collect()
        && values.values().all(|value| hex_width(value, 64))
}

fn revision_scope_valid(scope: &Scope) -> bool {
    scope.protocol == PROTOCOL_DOCUMENT
        && [&scope.commit, &scope.tree]
            .into_iter()
            .all(|s| hex_width(s, 40))
}

fn software_scope_valid(scope: &Scope) -> bool {
    revision_scope_valid(scope) && hex_width(&scope.desktop, 64) && hex_width(&scope.helper, 64)
}

fn anchors_valid(anchors: &Anchors) -> bool {
    software_scope_valid(&anchors.scope)
        && [&anchors.apk, &anchors.android_native, &anchors.cargo_lock]
            .into_iter()
            .all(|s| hex_width(s, 64))
        && peer_pins_valid(&anchors.partner_pins)
        && peer_pins_valid(&anchors.peer_binaries)
        && anchors.partner_pins.values().collect::<BTreeSet<_>>().len() == PEERS.len()
        && anchors
            .compatibility_fragment_sha256
            .as_deref()
            .is_none_or(|pin| hex_width(pin, 64))
}

fn build(value: &Value, anchors: &Anchors) -> Check {
    ensure(
        value["android_apk"] == anchors.apk
            && value["android_native"] == anchors.android_native
            && value["cargo_lock"] == anchors.cargo_lock,
        "APK, native image or Cargo.lock differs from anchors",
    )?;
    if let Some(pin) = &anchors.compatibility_fragment_sha256 {
        ensure(
            value["compatibility_fragment_sha256"] == *pin,
            "closed compatibility fixture differs from the independent pin",
        )?;
    }
    let pins = value["peer_pins"]
        .as_object()
        .ok_or("missing build peer pins")?;
    let bins = value["peer_binaries"]
        .as_object()
        .ok_or("missing peer binary identities")?;
    ensure(
        pins.len() == PEERS.len()
            && bins.len() == PEERS.len()
            && PEERS.iter().all(|role| {
                pins.get(*role).and_then(Value::as_str)
                    == anchors.partner_pins.get(*role).map(String::as_str)
                    && bins.get(*role).and_then(Value::as_str)
                        == anchors.peer_binaries.get(*role).map(String::as_str)
            }),
        "peer identities or builds differ from anchors",
    )
}

fn isolation(value: &Value, anchors: &Anchors) -> Check {
    let processes = value["processes"]
        .as_array()
        .ok_or("missing isolation observations")?;
    ensure(
        processes.len() == PEERS.len() + 2
            && processes
                .iter()
                .filter_map(|p| count(&p["pid"]))
                .collect::<BTreeSet<_>>()
                .len()
                == processes.len(),
        "expected five distinct isolated processes",
    )?;
    for (role, peer) in [("broker", None), ("cuda", None)]
        .into_iter()
        .chain(PEERS.into_iter().map(|role| ("read-helper", Some(role))))
    {
        let mut matches = processes
            .iter()
            .filter(|p| p["role"] == role && p.get("peer").and_then(Value::as_str) == peer);
        let process = matches
            .next()
            .ok_or_else(|| format!("missing isolation process {role} {peer:?}"))?;
        ensure(matches.next().is_none(), "duplicate isolation role")?;
        if matches!(role, "broker" | "read-helper") {
            ensure(
                process["binary"] == anchors.scope.helper,
                "isolated broker or read helper differs from the pinned image",
            )?;
        }
        if let Some(peer) = peer {
            ensure(
                process["read_fragment"]["peer_pin"] == anchors.partner_pins[peer],
                "isolated read helper uses a different peer",
            )?;
        }
        let observed = &process["read_fragment"];
        ensure(
            positive(&process["pid"])
                && positive(&process["parent_pid"])
                && process["parent_pid"] != process["pid"]
                && digest(&process["binary"])
                && process["token"] == "AppContainer"
                && count(&process["unlisted_handles"]) == Some(0)
                && observed["pid"] == process["pid"]
                && count(&observed["bytes"]) == Some(3072)
                && digest(&observed["sha256"]),
            "isolated process lacks a verified fragment read or token",
        )?;
        for denial in DENIALS {
            let result = &process["denied"][denial];
            ensure(
                result["pid"] == process["pid"]
                    && ((result["source"] == "win32" && count(&result["code"]) == Some(5))
                        || (result["source"] == "python_errno"
                            && count(&result["code"]) == Some(13))),
                "missing or inconsistent access denial",
            )?;
        }
        ensure(
            all_times(&[
                &process["started_ms"],
                &observed["at_ms"],
                &process["exited_ms"],
                &process["empty_job_ms"],
            ]),
            "fragment or release time is inconsistent",
        )?;
    }
    Ok(())
}

fn traffic(value: &Value, anchors: &Anchors) -> Check {
    let probes = value["shared_probe"]
        .as_array()
        .ok_or("missing traffic probes")?;
    ensure(
        probes.len() == PEERS.len()
            && count(&value["rows_scored"]).is_some_and(|n| (1..128).contains(&n)),
        "expected three traffic probes from a qualification run",
    )?;
    for peer in PEERS {
        let observation = probes
            .iter()
            .find(|row| row["role"] == peer)
            .ok_or_else(|| format!("missing traffic probe for {peer}"))?;
        ensure(
            observation["pin"] == anchors.partner_pins[peer]
                && positive(&observation["verified_uses"])
                && digest(&observation["verified_fragment"])
                && observation["use_digest"] == observation["verified_fragment"]
                && all_times(&[
                    &observation["received_at_ms"],
                    &observation["use_at_ms"],
                    &observation["terminal_ms"],
                    &observation["release_ms"],
                ]),
            "traffic scope or read/use/terminal/release sequence disagrees",
        )?;
    }
    Ok(())
}

fn quality(value: &Value, anchors: &Anchors) -> Check {
    ensure(
        value["target_sha256"] == TARGET
            && count(&value["questions"]) == Some(128)
            && value["status"] == "QUALITY_GAIN_NOT_DEMONSTRATED"
            && count(&value["leave_one_out_same_choice"]) == Some(128)
            && value["cross_half_same_choice"] == serde_json::json!([64, 64])
            && ["exactlocal", "exactresume"].into_iter().all(|name| {
                let archived = &value["archived_trials"][name];
                count(&archived["score_values_exact"]) == Some(512)
                    && count(&archived["pages_exact"]) == Some(128)
            }),
        "frozen target or archived controls differ",
    )?;
    let first = &value["short_check"];
    ensure(
        first["commit"] == anchors.scope.commit
            && first["action"] == "score-short"
            && count(&first["rows"]) == Some(1)
            && count(&first["matched_values"]) == Some(4)
            && count(&first["matched_pages"]) == Some(1)
            && digest(&first["page"]),
        "current candidate lacks the exact [0] comparison",
    )
}

fn quota(value: &Value) -> Check {
    let samples = value["samples"].as_array().ok_or("missing quota samples")?;
    for event in QUOTA_EVENTS {
        let mut matches = samples.iter().filter(|row| row["event"] == event);
        let row = matches
            .next()
            .ok_or_else(|| format!("missing quota event {event}"))?;
        ensure(matches.next().is_none(), "quota event is ambiguous")?;
        let (Some(before), Some(after), Some(bound)) = (
            count(&row["before"]),
            count(&row["after"]),
            count(&row["bound"]),
        ) else {
            return Err(format!("invalid quota totals for {event}"));
        };
        let valid = match event {
            "forward-roll" => {
                count(&row["open_before"]).is_some_and(|open| open > 0 && open <= before.min(after))
                    && row["open_before"] == row["open_after"]
                    && count(&row["day_after"])
                        .zip(count(&row["day_before"]))
                        .is_some_and(|(next, old)| next > old)
            }
            "restart" | "duplicate-receipt" => before == after,
            _ => before == after && count(&row["denied_bytes"]) == Some(0),
        };
        ensure(
            valid && before <= bound && after <= bound,
            "quota transitions or limits disagree",
        )?;
    }
    Ok(())
}

fn stop(value: &Value) -> Check {
    let attempts = value["attempts"]
        .as_array()
        .ok_or("missing Stop attempts")?;
    ensure(
        attempts.len() == STOP_PHASES.len()
            && attempts
                .iter()
                .filter_map(|row| generation(&row["generation"]))
                .collect::<BTreeSet<_>>()
                .len()
                == STOP_PHASES.len(),
        "Stop attempts require five distinct generations",
    )?;
    for phase in STOP_PHASES {
        let trace = attempts
            .iter()
            .find(|row| row["phase"] == phase)
            .ok_or_else(|| format!("missing Stop phase {phase}"))?;
        ensure(
            generation(&trace["next_generation"]).is_some()
                && trace["generation"] != trace["next_generation"]
                && trace["generation"] == trace["terminal_generation"]
                && count(&trace["stop_exit"]) == Some(0)
                && count(&trace["result_commits"]) == Some(0)
                && all_times(&[
                    &trace["phase_ms"],
                    &trace["stop_ms"],
                    &trace["ack_ms"],
                    &trace["terminal_ms"],
                    &trace["quiescent_ms"],
                    &trace["settled_ms"],
                    &trace["release_ms"],
                    &trace["readmit_ms"],
                ]),
            "Stop generations, results or terminal sequence disagree",
        )?;
        if phase == "executing" {
            ensure(
                all_times(&[
                    &trace["kernel_at_ms"],
                    &trace["phase_ms"],
                    &trace["stop_ms"],
                    &trace["kernel_done_ms"],
                    &trace["quiescent_ms"],
                ]) && trace["kernel_at_ms"] != trace["stop_ms"]
                    && trace["stop_ms"] != trace["kernel_done_ms"],
                "Stop execution interval does not enclose the phase and end by quiescence",
            )?;
        }
    }
    Ok(())
}

fn compatibility(value: &Value, anchors: &Anchors) -> Check {
    ensure(
        value["parent_mt"] == MT_COMPATIBILITY_PARENT
            && value["parent_ne"] == NATIVE_COMPATIBILITY_PARENT
            && value["test_tree"] == anchors.scope.tree
            && value["platforms"] == serde_json::json!(["linux-x64", "macos-arm64", "windows-x64"])
            && positive(&value["fixture"]["signed_inputs"])
            && count(&value["fixture"]["terminal_exit"]) == Some(0)
            && positive(&value["fixture"]["corrupt_copy_exit"]),
        "compatibility parents, tree, platforms or controls disagree",
    )
}

fn ci(value: &Value, anchors: &Anchors) -> Check {
    let jobs = value["jobs"].as_array().ok_or("missing CI jobs")?;
    ensure(
        jobs.len() == EXPECTED_JOBS.len()
            && jobs
                .iter()
                .filter_map(|job| count(&job["id"]))
                .collect::<BTreeSet<_>>()
                .len()
                == EXPECTED_JOBS.len(),
        "CI jobs must be complete and have unique IDs",
    )?;
    for (workflow, name) in EXPECTED_JOBS {
        let job = jobs
            .iter()
            .find(|job| job["workflow"] == workflow && job["name"] == name)
            .ok_or_else(|| format!("missing CI job {workflow}/{name}"))?;
        if !(job["conclusion"] == "success"
            && job["head_sha"] == anchors.scope.commit
            && job["checkout_sha"] == anchors.scope.commit
            && job["checkout_tree"] == anchors.scope.tree
            && positive(&job["id"]))
        {
            return Err(format!(
                "CI checkout or result differs for {workflow}/{name}"
            ));
        }
    }
    Ok(())
}

fn review(source: &str, bytes: &[u8], anchors: &Anchors) -> Check {
    if source == "protocol" {
        ensure(
            revision_scope_valid(&anchors.scope),
            "missing or invalid protocol revision scope",
        )?;
        return ensure(
            hex(&hash(bytes)) == PROTOCOL_DOCUMENT,
            "protocol bytes do not match registered digest",
        );
    }
    if matches!(source, "ci" | "compatibility") {
        ensure(
            software_scope_valid(&anchors.scope),
            "missing or invalid independent software scope",
        )?;
    } else {
        ensure(
            anchors_valid(anchors),
            "missing or invalid independent anchors",
        )?;
    }
    let value = parse_unique_json(bytes).map_err(|error| format!("malformed JSON: {error}"))?;
    if source != "quality" {
        scoped(&value, anchors)?;
    }
    match source {
        "build" => build(&value, anchors),
        "isolation" => isolation(&value, anchors),
        "traffic" => traffic(&value, anchors),
        "quality" => quality(&value, anchors),
        "quota" => quota(&value),
        "stop" => stop(&value),
        "ui" => {
            let report = ui_evidence::assess(&value);
            if report.accepted {
                Ok(())
            } else {
                Err(report
                    .problems
                    .into_iter()
                    .map(|p| format!("{}: {}", p.field, p.reason))
                    .collect::<Vec<_>>()
                    .join("; "))
            }
        }
        "compatibility" => compatibility(&value, anchors),
        "ci" => ci(&value, anchors),
        _ => Err("unknown campaign evidence source".into()),
    }
}

/// Reviews document semantics only. Runtime authority still verifies primary
/// frames, the independently approved index, and all fresh device observations.
pub fn inspect(anchors: &Anchors, documents: &BTreeMap<String, Vec<u8>>) -> Inspection {
    let sources: Vec<_> = SOURCES
        .into_iter()
        .map(|source| {
            let Some(bytes) = documents.get(source) else {
                return DocumentCheck {
                    source,
                    status: Status::Missing,
                    sha256: None,
                    reason: "required document has not been produced".into(),
                };
            };
            let (status, reason) = match review(source, bytes, anchors) {
                Ok(()) => (
                    Status::SummaryVerified,
                    "document semantics verified".into(),
                ),
                Err(reason) => (Status::Invalid, reason),
            };
            DocumentCheck {
                source,
                status,
                sha256: Some(hex(&hash(bytes))),
                reason,
            }
        })
        .collect();
    let verified_summaries = sources
        .iter()
        .filter(|check| check.status == Status::SummaryVerified)
        .count();
    Inspection {
        scope: anchors.scope.clone(),
        sources,
        verified_summaries,
        required_summaries: SOURCES.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn isolation_summary_rejects_a_foreign_broker_image_and_self_parent() {
        let anchors = anchors();
        let processes: Vec<_> = [("broker", None), ("cuda", None)]
            .into_iter()
            .chain(PEERS.into_iter().map(|peer| ("read-helper", Some(peer))))
            .enumerate()
            .map(|(index, (role, peer))| {
                let pid = index + 10;
                let denied: BTreeMap<_, _> = DENIALS
                    .into_iter()
                    .map(|name| (name, json!({"pid":pid,"source":"win32","code":5})))
                    .collect();
                json!({
                    "pid":pid,"parent_pid":100,"role":role,"peer":peer,
                    "binary":anchors.scope.helper,"token":"AppContainer","unlisted_handles":0,
                    "denied":denied,"started_ms":100,"exited_ms":102,"empty_job_ms":103,
                    "read_fragment":{"pid":pid,"bytes":3072,"sha256":"ab".repeat(32),"at_ms":101,
                        "peer_pin":peer.map(|name| &anchors.partner_pins[name])}
                })
            })
            .collect();
        let original = json!({"processes":processes});
        assert!(isolation(&original, &anchors).is_ok());
        let mut foreign = original.clone();
        foreign["processes"][0]["binary"] = json!("ff".repeat(32));
        assert!(isolation(&foreign, &anchors).is_err());
        let mut impossible = original;
        impossible["processes"][2]["parent_pid"] = impossible["processes"][2]["pid"].clone();
        assert!(isolation(&impossible, &anchors).is_err());
    }

    fn anchors() -> Anchors {
        Anchors {
            scope: Scope {
                commit: "1".repeat(40),
                tree: "2".repeat(40),
                desktop: "3".repeat(64),
                helper: "4".repeat(64),
                protocol: PROTOCOL_DOCUMENT.into(),
            },
            apk: "5".repeat(64),
            android_native: "6".repeat(64),
            cargo_lock: "7".repeat(64),
            peer_binaries: PEERS
                .into_iter()
                .map(|name| (name.into(), "8".repeat(64)))
                .collect(),
            traffic_probe: None,
            isolation_probe: None,
            ui_work: None,
            stop_acknowledgements: None,
            quality_probe: None,
            compatibility_fragment_sha256: None,
            partner_pins: PEERS
                .into_iter()
                .zip(['a', 'b', 'c'])
                .map(|(name, value)| (name.into(), value.to_string().repeat(64)))
                .collect(),
        }
    }

    #[test]
    fn protocol_diagnosis_does_not_require_peer_or_apk_anchors() {
        let mut partial = anchors();
        partial.apk.clear();
        partial.partner_pins.clear();
        let files = BTreeMap::from([("protocol".into(), b"changed protocol bytes".to_vec())]);
        let result = inspect(&partial, &files);
        let protocol = result
            .sources
            .iter()
            .find(|entry| entry.source == "protocol")
            .unwrap();
        assert_eq!(protocol.status, Status::Invalid);
        assert_eq!(
            protocol.reason,
            "protocol bytes do not match registered digest"
        );
        assert_eq!(result.verified_summaries, 0);
        partial.scope.tree.clear();
        let wrong_scope = review("protocol", &files["protocol"], &partial);
        assert_eq!(
            wrong_scope,
            Err("missing or invalid protocol revision scope".into()),
        );
    }

    #[test]
    fn software_evidence_does_not_depend_on_device_enrollment() {
        let mut anchors = anchors();
        anchors.apk.clear();
        anchors.android_native.clear();
        anchors.peer_binaries.clear();
        anchors.partner_pins.clear();
        let jobs: Vec<_> = EXPECTED_JOBS
            .into_iter()
            .enumerate()
            .map(|(id, (workflow, name))| {
                json!({"workflow":workflow, "name":name, "id":id + 1,
                    "conclusion":"success", "head_sha":anchors.scope.commit,
                    "checkout_sha":anchors.scope.commit, "checkout_tree":anchors.scope.tree})
            })
            .collect();
        let files = BTreeMap::from([
            (
                "ci".into(),
                serde_json::to_vec(&json!({"scope":anchors.scope, "jobs":jobs})).unwrap(),
            ),
            (
                "compatibility".into(),
                serde_json::to_vec(&json!({
                    "scope":anchors.scope, "test_tree":anchors.scope.tree,
                    "parent_mt":MT_COMPATIBILITY_PARENT, "parent_ne":NATIVE_COMPATIBILITY_PARENT,
                    "platforms":["linux-x64","macos-arm64","windows-x64"],
                    "fixture":{"signed_inputs":1,"terminal_exit":0,"corrupt_copy_exit":1}
                }))
                .unwrap(),
            ),
            (
                "build".into(),
                serde_json::to_vec(&json!({"scope":anchors.scope})).unwrap(),
            ),
        ]);
        let report = inspect(&anchors, &files);
        assert_eq!(report.verified_summaries, 2);
        assert_eq!(report.sources[0].status, Status::Invalid);

        anchors.scope.desktop.clear();
        let report = inspect(&anchors, &files);
        assert_eq!(report.verified_summaries, 0);
    }

    #[test]
    fn compatibility_preserves_the_registered_mt_and_native_parents() {
        let anchors = anchors();
        let document = json!({
            "parent_mt": MT_COMPATIBILITY_PARENT,
            "parent_ne": NATIVE_COMPATIBILITY_PARENT,
            "test_tree": anchors.scope.tree,
            "platforms": ["linux-x64", "macos-arm64", "windows-x64"],
            "fixture": {"signed_inputs": 45, "terminal_exit": 0, "corrupt_copy_exit": 1}
        });
        assert!(compatibility(&document, &anchors).is_ok());
        for (field, replacement) in [
            ("parent_mt", NATIVE_COMPATIBILITY_PARENT),
            ("parent_ne", MT_COMPATIBILITY_PARENT),
            ("test_tree", MT_COMPATIBILITY_PARENT),
        ] {
            let mut altered = document.clone();
            altered[field] = replacement.into();
            assert!(compatibility(&altered, &anchors).is_err());
        }
    }

    #[test]
    fn quota_rollover_requires_a_real_open_reservation() {
        let valid = json!({
            "samples":[
                {"event":"forward-roll","before":120,"after":60,"bound":200,
                 "open_before":60,"open_after":60,"day_before":7,"day_after":8},
                {"event":"backward-day","before":60,"after":60,"bound":200,"denied_bytes":0},
                {"event":"restart","before":60,"after":60,"bound":200},
                {"event":"lot-rejected","before":60,"after":60,"bound":200,"denied_bytes":0},
                {"event":"duplicate-receipt","before":60,"after":60,"bound":200},
            ]
        });
        assert!(quota(&valid).is_ok());
        let mut empty_hold = valid.clone();
        empty_hold["samples"][0]["open_before"] = json!(0);
        empty_hold["samples"][0]["open_after"] = json!(0);
        let mut smaller_than_hold = valid;
        smaller_than_hold["samples"][0]["after"] = json!(59);
        assert!(
            quota(&empty_hold).is_err() && quota(&smaller_than_hold).is_err(),
            "the forward-roll witness must carry a real reservation charged to both days"
        );
    }

    #[test]
    fn executing_stop_requires_an_active_kernel_and_a_quiescent_exit() {
        let attempts: Vec<_> = STOP_PHASES
            .into_iter()
            .enumerate()
            .map(|(ordinal, phase)| {
                let generation = (ordinal + 1).to_string();
                json!({
                    "phase": phase, "generation": generation, "terminal_generation": generation,
                    "next_generation": (ordinal + 11).to_string(),
                    "phase_ms": 100, "stop_ms": 104, "ack_ms": 105, "terminal_ms": 106,
                    "quiescent_ms": 108, "settled_ms": 109, "release_ms": 110, "readmit_ms": 111,
                    "stop_exit": 0, "result_commits": 0,
                    "kernel_at_ms": 99, "kernel_done_ms": 106,
                })
            })
            .collect();
        let valid = json!({ "attempts": attempts });
        assert!(stop(&valid).is_ok());
        let mut accepted_too_early = valid.clone();
        accepted_too_early["attempts"][4]["kernel_at_ms"] = json!(101);
        let mut still_running = valid;
        still_running["attempts"][4]["kernel_done_ms"] = json!(109);
        assert!(
            stop(&accepted_too_early).is_err() && stop(&still_running).is_err(),
            "an executing observation outside the kernel or kernel work after Job quiescence must be rejected"
        );
    }

    #[test]
    fn inspection_reports_all_missing_inputs_and_refuses_changed_bytes() {
        let anchors = anchors();
        let document = json!({"scope": anchors.scope, "android_apk": anchors.apk,
            "android_native": anchors.android_native, "cargo_lock": anchors.cargo_lock,
            "peer_pins": anchors.partner_pins, "peer_binaries": anchors.peer_binaries});
        let supplied = BTreeMap::from([
            ("build".into(), serde_json::to_vec(&document).unwrap()),
            ("protocol".into(), b"altered protocol".to_vec()),
        ]);
        let report = inspect(&anchors, &supplied);
        assert_eq!(report.sources.len(), 10);
        assert_eq!(report.verified_summaries, 1);
        assert_eq!(report.sources[0].status, Status::SummaryVerified);
        assert_eq!(report.sources[1].status, Status::Invalid);
        assert!(
            report.sources[2..]
                .iter()
                .all(|source| source.status == Status::Missing)
        );
    }

    #[test]
    fn admission_evidence_requires_a_single_definition_for_each_member() {
        let anchors = anchors();
        let document = json!({
            "scope": anchors.scope, "android_apk": anchors.apk,
            "android_native": anchors.android_native, "cargo_lock": anchors.cargo_lock,
            "peer_pins": anchors.partner_pins, "peer_binaries": anchors.peer_binaries,
        });
        let regular = serde_json::to_string(&document).unwrap();
        assert!(review("build", regular.as_bytes(), &anchors).is_ok());
        let duplicate = format!(
            "{},\"android_apk\":{}}}",
            regular.strip_suffix('}').unwrap(),
            document["android_apk"],
        );
        let report = inspect(
            &anchors,
            &BTreeMap::from([("build".into(), duplicate.into_bytes())]),
        );
        assert_eq!(report.verified_summaries, 0);
        assert_eq!(report.sources[0].status, Status::Invalid);
        assert!(
            report.sources[0]
                .reason
                .contains("duplicate JSON object member")
        );
    }

    #[test]
    fn a_success_conclusion_cannot_replace_checkout_of_this_tree() {
        let anchors = anchors();
        let mut jobs: Vec<_> = EXPECTED_JOBS
            .into_iter()
            .enumerate()
            .map(|(id, (workflow, name))| {
                json!({"workflow": workflow, "name": name, "id": id + 1, "conclusion": "success",
                "head_sha": anchors.scope.commit, "checkout_sha": anchors.scope.commit,
                "checkout_tree": anchors.scope.tree})
            })
            .collect();
        assert!(ci(&json!({"jobs": jobs}), &anchors).is_ok());
        jobs[0]["checkout_tree"] = json!("a".repeat(40));
        assert!(
            ci(&json!({"jobs": jobs}), &anchors)
                .unwrap_err()
                .contains("checkout")
        );
    }
}
