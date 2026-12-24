//! Reconcile the independently collected Worker and Coordinator Storage records.
use crate::{parse_id, pilot_score::parse_unique_json};
use serde::Serialize;
use serde_json::{Value, json};
use std::io;

const MAX_SAFE_COUNT: u64 = (1 << 53) - 1;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Verdict {
    #[serde(rename = "NOT RUN")]
    NotRun,
    #[serde(rename = "BLOCKED")]
    Blocked,
    #[serde(rename = "FAIL")]
    Fail,
    #[serde(rename = "PASS")]
    Pass,
}

#[derive(Serialize)]
pub struct Report {
    format: &'static str,
    script_operation_executed: bool,
    worker_progress: Value,
    coordinator_commit: Option<Value>,
    signature_verification: &'static str,
    pub scenario_verdict: Verdict,
    reason: Option<&'static str>,
}

fn count(value: &Value) -> Option<u64> {
    if let Some(integer) = value.as_u64() {
        return (integer <= MAX_SAFE_COUNT).then_some(integer);
    }
    let number = value.as_f64()?;
    (number.fract() == 0.0 && (0.0..=MAX_SAFE_COUNT as f64).contains(&number))
        .then_some(number as u64)
}

fn digest(value: &Value) -> bool {
    value.as_str().is_some_and(|hash| parse_id(hash).is_ok())
}

fn source_matches(worker: &Value, coordinator: &Value, build: &Value) -> bool {
    let source = &build["source"];
    source.as_str().is_some_and(|source| {
        source.len() == 40
            && source
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    }) && worker["source"] == *source
        && coordinator["source"] == *source
        && digest(&build["worker_sha256"])
        && digest(&build["coordinator_sha256"])
        && worker["service_sha256"] == build["worker_sha256"]
        && coordinator["coordinator_sha256"] == build["coordinator_sha256"]
}

fn receipt_matches(
    worker: &Value,
    coordinator: &Value,
    progress: &Value,
    assignment: &Value,
    ack: &Value,
) -> bool {
    let id = &assignment["id"];
    let artifact = &assignment["artifact"];
    let generation = count(&progress["generation"]);
    let durable = count(&progress["durable_bytes"]);
    progress["phase"] == "committed"
        && worker["status"] == "PASS"
        && coordinator["status"] == "PASS"
        && id.as_str().is_some_and(|id| !id.is_empty())
        && progress["assignment"] == *id
        && ack["id"] == *id
        && generation.is_some()
        && generation == count(&assignment["generation"])
        && digest(artifact)
        && progress["artifact_sha256"] == *artifact
        && coordinator["artifact"] == *artifact
        && ack["artifact"] == *artifact
        && durable.is_some_and(|bytes| bytes > 0)
        && durable == count(&progress["total_bytes"])
        && durable == count(&assignment["bytes"])
        && durable == count(&ack["bytes"])
}

pub fn review(worker: &[u8], coordinator: &[u8], build: &[u8]) -> io::Result<Report> {
    fn record(bytes: &[u8]) -> io::Result<Value> {
        let value = parse_unique_json(bytes)?;
        if !value.is_object() {
            return Err(io::Error::other("Storage evidence must be a JSON object"));
        }
        Ok(value)
    }
    Ok(reconcile(
        &record(worker)?,
        &record(coordinator)?,
        &record(build)?,
    ))
}

fn reconcile(worker: &Value, coordinator: &Value, build: &Value) -> Report {
    let operation = worker["script_operation_executed"] == true;
    let progress = &worker["worker_progress"];
    let transfer = &coordinator["transfer"];
    let assignment = &transfer["assignment"];
    let journal = &transfer["journal"];
    let committed = assignment["state"] == "completed";
    let mut completions = journal["pages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|page| page["events"].as_array().into_iter().flatten())
        .filter(|event| event["event"] == "completed");
    let ack = completions.next().filter(|_| completions.next().is_none());
    use Verdict::{Blocked, Fail, NotRun, Pass};
    let (scenario_verdict, reason) = match (operation, committed, progress.is_null(), ack) {
        (false, false, true, _) => (NotRun, None),
        _ if !source_matches(worker, coordinator, build) => {
            (Fail, Some("revision_or_binary_mismatch"))
        }
        (_, false, _, _) if progress["phase"] != "committed" => (
            if worker["status"] == "FAIL" || coordinator["status"] == "FAIL" {
                Fail
            } else {
                Blocked
            },
            Some("commit_not_observed"),
        ),
        (true, true, false, Some(ack)) if journal["complete"] == true => {
            if receipt_matches(worker, coordinator, progress, assignment, ack) {
                (Pass, None)
            } else {
                (Fail, Some("assignment_generation_digest_or_bytes_conflict"))
            }
        }
        _ => (Fail, Some("commit_evidence_incomplete")),
    };
    Report {
        format: "kvalah-registered-storage-evidence/1",
        script_operation_executed: operation,
        worker_progress: progress.clone(),
        coordinator_commit: committed.then(|| {
            json!({
                "assignment": assignment["id"],
                "generation": assignment["generation"],
                "digest": assignment["artifact"],
                "durable_bytes": assignment["bytes"],
                "authenticated_path": coordinator["physical"] == true,
            })
        }),
        // The runtime recorded transport authentication. The report has no signed wire record.
        signature_verification: "not_independently_verified",
        scenario_verdict,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Value, Value, Value) {
        let commit = "a".repeat(40);
        let worker = "2".repeat(64);
        let coordinator = "3".repeat(64);
        let digest = "f".repeat(64);
        (
            json!({
                "source": &commit, "status":"PASS", "service_sha256": &worker,
                "script_operation_executed": true,
                "worker_progress":{
                    "phase":"committed", "assignment":"fixture-assignment", "generation":2,
                    "artifact_sha256": &digest, "durable_bytes":1024, "total_bytes":1024
                }
            }),
            json!({
                "source": &commit,"status":"PASS","physical":true,"artifact": &digest,
                "coordinator_sha256": &coordinator,
                "transfer":{
                    "assignment":{"id":"fixture-assignment","generation":2,"artifact": &digest,"bytes":1024,"state":"completed"},
                    "journal":{"complete":true,"pages":[{"events":[{"event":"completed","id":"fixture-assignment","artifact": &digest,"bytes":1024}]}]}
                }
            }),
            json!({"source":commit,"worker_sha256":worker,"coordinator_sha256":coordinator}),
        )
    }

    #[test]
    fn matches_the_terminal_receipt_without_claiming_signature_review() {
        let (worker, coordinator, build) = fixture();
        let report = serde_json::to_value(reconcile(&worker, &coordinator, &build)).unwrap();
        assert_eq!(report["scenario_verdict"], "PASS");
        assert_eq!(report["coordinator_commit"]["authenticated_path"], true);
        assert_eq!(
            report["signature_verification"],
            "not_independently_verified"
        );
    }

    #[test]
    fn rejects_stale_or_ambiguous_commit_records() {
        let (worker, coordinator, build) = fixture();
        for (key, replacement) in [
            ("generation", json!(1)),
            ("artifact_sha256", json!("d".repeat(64))),
            ("durable_bytes", json!(512)),
            ("total_bytes", json!(9_007_199_254_740_992_u64)),
        ] {
            let mut changed = worker.clone();
            changed["worker_progress"][key] = replacement;
            assert!(reconcile(&changed, &coordinator, &build).scenario_verdict == Verdict::Fail);
        }
        let mut duplicated = coordinator.clone();
        let pages = duplicated["transfer"]["journal"]["pages"]
            .as_array_mut()
            .unwrap();
        pages.push(pages[0].clone());
        let report = reconcile(&worker, &duplicated, &build);
        assert_eq!(report.reason, Some("commit_evidence_incomplete"));
        let mut changed = worker.clone();
        changed["service_sha256"] = json!("0".repeat(64));
        assert_eq!(
            reconcile(&changed, &coordinator, &build).reason,
            Some("revision_or_binary_mismatch")
        );
    }

    #[test]
    fn rejects_ambiguous_primary_json() {
        assert!(review(br#"{"status":"FAIL","status":"PASS"}"#, b"{}", b"{}").is_err());
        assert!(review(b"{}", b"[]", b"{}").is_err());
        assert!(review(b"{}", b"{}", br#"{"source":"#).is_err());
    }

    #[test]
    fn separates_unstarted_work_and_an_unacknowledged_commit() {
        let (mut worker, mut coordinator, build) = fixture();
        assert!(reconcile(&json!({}), &json!({}), &build).scenario_verdict == Verdict::NotRun);
        coordinator["transfer"] = json!({});
        coordinator["status"] = json!("BLOCKED");
        assert!(reconcile(&worker, &coordinator, &build).scenario_verdict == Verdict::Fail);
        worker["worker_progress"] = Value::Null;
        worker["status"] = json!("BLOCKED");
        assert!(reconcile(&worker, &coordinator, &build).scenario_verdict == Verdict::Blocked);
        worker["status"] = json!("FAIL");
        assert!(reconcile(&worker, &coordinator, &build).scenario_verdict == Verdict::Fail);
    }
}
