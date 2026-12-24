//! Offline attempt reconstruction. Archive records never authorize dispatch.
use crate::{hash, hex, short_campaign::ScoredRows, short_pages::Role};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCode {
    GpuSampleDeadline,
    GpuRefreshDeadline,
    GpuUtilizationUnknown,
    GpuDriverFailed,
    GpuSensorChildFailed,
    TcpConnectTimeout,
    TcpConnectFailed,
    FragmentRelayFailed,
    FragmentChildFailed,
    PeerEnrollmentFailed,
    AuthorityRefused,
    StageRefused,
    CleanupFailed,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    PeerEnrollment,
    FragmentConnect,
    FragmentDelivery,
    PageAssembly,
    AfterPagesBeforeCudaFrame,
    GpuPreparation,
    GpuObservation,
    CudaExecution,
    Terminal,
    Release,
    Unknown,
}

#[derive(Debug, Serialize)]
pub struct EvidenceRef {
    file: &'static str,
    line: Option<usize>,
    sha256: String,
}

#[derive(Debug, Serialize)]
pub struct Failure {
    code: FailureCode,
    phase: Phase,
    role: Option<Role>,
    pid: Option<u32>,
    sequence: Option<u64>,
    monotonic_ns: Option<String>,
    evidence: EvidenceRef,
    limit: &'static str,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    RecordedAccepted,
    Failed,
    Unknown,
}

#[derive(Debug, Serialize)]
pub struct Replay {
    commit: String,
    run: String,
    generation: Option<String>,
    generation_conflict: bool,
    outcome: Outcome,
    outer_phase: Option<String>,
    launcher_marker_present: bool,
    supervisor_pid: Option<u32>,
    observed_exit: Option<i32>,
    cuda_row_receipt_verified: bool,
    first_failure: Option<Failure>,
    later_failures: Vec<Failure>,
    release_reported: Option<bool>,
    release_errors: usize,
    evidence: Vec<EvidenceRef>,
}

pub struct ArchivedAttempt<'a> {
    pub execution: &'a [u8],
    pub launcher_marker: Option<&'a [u8]>,
    pub frames: Option<&'a [u8]>,
    pub diagnostic: Option<&'a [u8]>,
    pub accepted: Option<&'a [u8]>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn hex_width(text: &str, width: usize) -> bool {
    text.len() == width && text.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn generation(value: &Value) -> Option<&str> {
    let text = value.as_str()?;
    let n = text.parse::<u64>().ok()?;
    (n > 0 && n.to_string() == text).then_some(text)
}

fn pid(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok().filter(|pid| *pid != 0)
}

fn role(value: &Value) -> Option<Role> {
    serde_json::from_value(value.clone()).ok()
}

fn reference(file: &'static str, line: Option<usize>, bytes: &[u8]) -> EvidenceRef {
    EvidenceRef {
        file,
        line,
        sha256: hex(&hash(bytes)),
    }
}

fn optional_json(bytes: Option<&[u8]>) -> io::Result<Option<Value>> {
    Ok(bytes.map(serde_json::from_slice).transpose()?)
}

#[derive(Default)]
struct FrameSummary {
    native_pid: Option<u32>,
    exit: Option<i32>,
    accepted: Option<String>,
    valid_order: bool,
    verified_terminal: bool,
    diagnostic_digest: Option<String>,
    complete_diagnostics: Option<bool>,
}

fn verified_record(
    line: &str,
    row: &Value,
    previous: Option<&str>,
    offset: usize,
) -> io::Result<String> {
    let (payload, _) = line
        .rsplit_once(",\"record_sha256\":")
        .ok_or_else(|| invalid("missing frame journal record hash"))?;
    let mut content = payload.as_bytes().to_vec();
    content.push(b'}');
    let digest = hex(&hash(&content));
    if row["record_sha256"] != digest
        || row["journal_seq"].as_u64() != Some(offset as u64)
        || !matches!(
            row.get("previous_sha256"),
            Some(Value::Null | Value::String(_))
        )
        || row["previous_sha256"].as_str() != previous
    {
        return Err(invalid("frame journal record chain changed"));
    }
    Ok(digest)
}

fn frames(bytes: &[u8]) -> io::Result<FrameSummary> {
    let mut result = FrameSummary {
        valid_order: true,
        ..FrameSummary::default()
    };
    let mut last_stamp = None;
    let mut previous = None;
    let mut chained = false;
    for (offset, line) in std::str::from_utf8(bytes)
        .map_err(io::Error::other)?
        .lines()
        .enumerate()
    {
        let row: Value = serde_json::from_str(line)?;
        if offset == 0 {
            chained = row["schema"] == 3;
        }
        if chained {
            previous = Some(verified_record(line, &row, previous.as_deref(), offset)?);
        }
        let stamp = row["mono_ns"]
            .as_str()
            .and_then(|tick| tick.parse::<u64>().ok());
        result.valid_order &= stamp.is_some() && last_stamp.is_none_or(|last| stamp >= Some(last));
        last_stamp = stamp;
        match row["state"].as_str() {
            Some("native-launch") => result.native_pid = pid(&row["pid"]),
            Some("native-diagnostics-closed") if chained => {
                if result.complete_diagnostics.is_some() {
                    return Err(invalid("duplicate native diagnostic terminal"));
                }
                result.complete_diagnostics = row["capture_complete"].as_bool();
                result.diagnostic_digest = row["sha256"]
                    .as_str()
                    .filter(|value| hex_width(value, 64))
                    .map(str::to_owned);
                if result.complete_diagnostics.is_none() || result.diagnostic_digest.is_none() {
                    return Err(invalid("incomplete native diagnostic terminal"));
                }
            }
            Some("closed" | "reconcile" | "native-process-terminal") => {
                let code = row["native"]["code"]
                    .as_i64()
                    .or_else(|| row["exit"].as_i64());
                result.exit = code.and_then(|code| i32::try_from(code).ok());
                if row["verifiedTerminal"] == true && row["state"] == "closed" {
                    result.verified_terminal = true;
                    result.accepted = row["accepted"].as_str().map(str::to_owned);
                }
            }
            _ => {}
        }
    }
    Ok(result)
}

fn verify_received_receipt(
    summary: &Value,
    raw: &[u8],
    frames: &FrameSummary,
) -> io::Result<String> {
    let expected = summary["sha256"]
        .as_str()
        .ok_or_else(|| invalid("accepted digest missing"))?;
    if expected != hex(&hash(raw))
        || !frames.valid_order
        || !frames.verified_terminal
        || frames.complete_diagnostics == Some(false)
        || frames.accepted.as_deref() != Some(expected)
        || frames.exit != Some(0)
    {
        return Err(invalid("accepted receipt differs from supervisor terminal"));
    }
    let record: Value = serde_json::from_slice(raw)?;
    let binding = &record["binding"];
    let scoped_generation =
        generation(&binding["generation"]).ok_or_else(|| invalid("accepted generation missing"))?;
    let scores: ScoredRows = serde_json::from_value(record["scored"].clone())?;
    if generation(&summary["generation"]) != Some(scoped_generation)
        || summary["row_count"] != 3
        || scores.rows.len() != 3
        || scores.terminal["pid"] != scores.pid
        || scores.terminal["steps"] != 3
        || scores.terminal["frozen"] != true
        || record["accepted_at"].as_u64().is_none()
        || record["format"] != "kvalah.mt013.cache-qualification-accepted/1"
    {
        return Err(invalid(
            "accepted receipt does not describe this three-row result",
        ));
    }
    // Verification of the enclosed frame key reconstructs the archived
    // terminal. A physical verifier pins the key with independent material.
    scores.verify_frames()?;
    Ok(scoped_generation.into())
}

#[derive(Default)]
struct Context {
    fragment: bool,
    fragment_run: Option<String>,
    fragment_role: Option<Role>,
    fragment_pid: Option<u32>,
    fragment_eof: bool,
    assembling_pid: Option<u32>,
    assembly_finished: bool,
    generations: BTreeSet<String>,
}

impl Context {
    fn observe(&mut self, row: &Value) {
        if let Some(value) = generation(&row["generation"]) {
            self.generations.insert(value.into());
        }
        if row["appcontainer_launch"] == true {
            self.fragment = row["action"] == "pull-isolated-fragment";
            self.fragment_run = None;
            self.fragment_role = None;
            self.fragment_pid = self.fragment.then(|| pid(&row["pid"])).flatten();
            self.fragment_eof = false;
            self.assembling_pid = (row["action"] == "assemble-short")
                .then(|| pid(&row["pid"]))
                .flatten();
            // Some existing broker versions identify themselves in the
            // following authenticated assembly diagnostic.
        }
        if self.fragment && row["fragment_ready_to_connect"] == true {
            self.fragment_run = row["run"]
                .as_str()
                .filter(|run| hex_width(run, 16))
                .map(str::to_owned);
        }
        if self.fragment_run.is_some() && self.fragment_run.as_deref() == row["run"].as_str() {
            self.fragment_role = role(&row["planned_role"])
                .or_else(|| role(&row["short_transfer"]))
                .or(self.fragment_role);
        }
        if self.fragment
            && row["fragment_child_diagnostic"]
                .as_str()
                .is_some_and(|d| d.contains("UnexpectedEof"))
        {
            self.fragment_eof = true;
        }
        if row["broker"] == true && !self.fragment {
            self.assembling_pid = self.assembling_pid.or_else(|| pid(&row["pid"]));
        }
        if self.assembling_pid.is_some()
            && self.assembling_pid == pid(&row["pid"])
            && row["appcontainer_terminal"] == true
            && row["exit"] == 0
            && row["job_active"] == 0
            && row["job_drained"] == true
        {
            self.assembly_finished = true;
        }
    }

    fn failure(&self, line: &str, number: usize, raw: &[u8]) -> Option<Failure> {
        let body = line.strip_prefix("Error:")?;
        let (code, phase, owner, process, limit) = if body.contains("GPU telemetry deadline") {
            let code = if body.contains("NVML refresh deadline") {
                FailureCode::GpuRefreshDeadline
            } else {
                FailureCode::GpuSampleDeadline
            };
            let phase = if self.assembly_finished {
                Phase::AfterPagesBeforeCudaFrame
            } else {
                Phase::GpuObservation
            };
            (
                code,
                phase,
                Some(Role::Msi),
                None,
                "individual driver call not established by this record",
            )
        } else if body.contains("connection timed out") && self.fragment {
            (
                FailureCode::TcpConnectTimeout,
                Phase::FragmentConnect,
                self.fragment_role,
                self.fragment_pid,
                "transport timed out after the observed connect attempt",
            )
        } else if body.contains("isolated fragment child failed") {
            let limit = if self.fragment_eof {
                "receiver recorded EOF; cause of the peer closure is unknown"
            } else {
                "receiver exit observed; underlying child cause unknown"
            };
            (
                FailureCode::FragmentChildFailed,
                Phase::FragmentDelivery,
                self.fragment_role,
                self.fragment_pid,
                limit,
            )
        } else if body.contains("invalid lab stage") {
            (
                FailureCode::StageRefused,
                Phase::Unknown,
                None,
                None,
                "generic stage refusal",
            )
        } else {
            return None;
        };
        Some(Failure {
            code,
            phase,
            role: owner,
            pid: process,
            sequence: None,
            monotonic_ns: None,
            evidence: reference("profile-diagnostic.log", Some(number), raw),
            limit,
        })
    }
}

#[derive(Deserialize)]
struct NativeFailure {
    generation: String,
    phase: Phase,
    code: FailureCode,
    role: Role,
    pid: u32,
    sequence: u64,
    mono_ns: String,
}

fn native_failure(
    row: &Value,
    file: &'static str,
    number: usize,
    raw: &[u8],
) -> io::Result<Failure> {
    let entry: NativeFailure = serde_json::from_value(row.clone())?;
    if entry.pid == 0
        || entry.mono_ns.parse::<u64>().is_err()
        || generation(&Value::String(entry.generation)).is_none()
    {
        return Err(invalid("malformed native failure binding"));
    }
    Ok(Failure {
        code: entry.code,
        phase: entry.phase,
        role: Some(entry.role),
        pid: Some(entry.pid),
        sequence: Some(entry.sequence),
        monotonic_ns: Some(entry.mono_ns),
        evidence: reference(file, Some(number), raw),
        limit: "native observation; cleanup and settlement are separate",
    })
}

#[derive(Serialize)]
pub struct NativeDiagnostics {
    first_failure: Option<Failure>,
    other_failures: Vec<Failure>,
    conflicting_records: usize,
}

/// Read typed failures in the supervisor's observed order within one attempt.
pub fn native_diagnostics(
    raw: &[u8],
    file: &'static str,
    expected_generation: &str,
) -> Option<NativeDiagnostics> {
    let mut failures = Vec::new();
    let mut conflicting_records = 0;
    let mut sequence = BTreeMap::new();
    for (offset, line) in raw.split(|byte| *byte == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if row["event"] != "mt013-failure" {
            continue;
        }
        let read = || {
            let confirmed = native_failure(&row, file, offset + 1, line).ok()?;
            if row["generation"] != expected_generation {
                return None;
            }
            let key = (
                confirmed.role?,
                confirmed.pid?,
                row["run"].as_str().unwrap_or_default().to_owned(),
            );
            let order = (
                confirmed.sequence?,
                confirmed.monotonic_ns.as_ref()?.parse::<u64>().ok()?,
            );
            if sequence
                .get(&key)
                .is_some_and(|&(index, tick)| order.0 <= index || order.1 < tick)
            {
                return None;
            }
            Some((key, order, confirmed))
        };
        if let Some((key, order, confirmed)) = read() {
            sequence.insert(key, order);
            failures.push(confirmed);
        } else {
            conflicting_records += 1;
        }
    }
    if failures.is_empty() && conflicting_records == 0 {
        return None;
    }
    let first = failures.iter().position(|failure| {
        !matches!(
            failure.code,
            FailureCode::StageRefused | FailureCode::Unknown
        )
    });
    Some(NativeDiagnostics {
        first_failure: first.map(|index| failures.remove(index)),
        other_failures: failures,
        conflicting_records,
    })
}

pub fn replay(input: ArchivedAttempt<'_>) -> io::Result<Replay> {
    let ArchivedAttempt {
        execution,
        launcher_marker,
        frames: frame_log,
        diagnostic,
        accepted,
    } = input;
    let summary: Value = serde_json::from_slice(execution)?;
    let commit = summary["sha"]
        .as_str()
        .filter(|text| hex_width(text, 40))
        .ok_or_else(|| invalid("attempt revision is missing or malformed"))?;
    let run = summary["run"]
        .as_str()
        .filter(|value| hex_width(value, 16))
        .ok_or_else(|| invalid("attempt ID is missing or malformed"))?;
    if summary["stage"] != "warm"
        || summary["full_run_started"] != false
        || summary["FULL_RUN_ALLOWED"] != false
    {
        return Err(invalid(
            "attempt does not belong to the offline warm replay",
        ));
    }
    if optional_json(launcher_marker)?
        .is_some_and(|value| value["stage"].as_str().is_some_and(|stage| stage != "warm"))
    {
        return Err(invalid("launcher marker disagrees with attempt stage"));
    }
    let observed_frames = frame_log.map(frames).transpose()?.unwrap_or_default();
    if observed_frames
        .diagnostic_digest
        .as_ref()
        .is_some_and(|expected| diagnostic.is_none_or(|raw| &hex(&hash(raw)) != expected))
    {
        return Err(invalid("native diagnostic differs from its journal digest"));
    }
    let failure = &summary["error"];
    let mut context = Context::default();
    let mut failures = Vec::new();
    if failure["detail"].as_str().is_some_and(|message| {
        message.starts_with("ROG control exited ") && message.contains(" for enroll")
    }) {
        failures.push(Failure {
            code: FailureCode::PeerEnrollmentFailed,
            phase: Phase::PeerEnrollment,
            role: Some(Role::Rog),
            pid: None,
            sequence: None,
            monotonic_ns: None,
            evidence: reference("EXECUTION.json", None, execution),
            limit: "ROG enrollment command exited; remote cause not established",
        });
    }
    let mut native_sequence = BTreeMap::new();
    if let Some(raw) = diagnostic {
        for (offset, line) in raw.split(|byte| *byte == b'\n').enumerate() {
            let number = offset + 1;
            let line = std::str::from_utf8(line)
                .unwrap_or("")
                .trim_end_matches('\r');
            if let Ok(row) = serde_json::from_str::<Value>(line) {
                context.observe(&row);
                if row["event"] == "mt013-failure" {
                    let confirmed =
                        native_failure(&row, "profile-diagnostic.log", number, line.as_bytes())?;
                    let pid = confirmed
                        .pid
                        .ok_or_else(|| invalid("native failure has no process"))?;
                    let sequence = confirmed
                        .sequence
                        .ok_or_else(|| invalid("native failure has no sequence"))?;
                    let tick: u64 = confirmed
                        .monotonic_ns
                        .as_ref()
                        .and_then(|value| value.parse().ok())
                        .ok_or_else(|| invalid("native failure has no monotonic time"))?;
                    if native_sequence.insert(pid, (sequence, tick)).is_some_and(
                        |(last_sequence, last_tick)| sequence <= last_sequence || tick < last_tick,
                    ) {
                        return Err(invalid("native failure sequence or time went backwards"));
                    }
                    failures.push(confirmed);
                }
            } else if let Some(event) = context.failure(line, number, line.as_bytes()) {
                let redundant = failures.last().is_some_and(|previous| {
                    previous.monotonic_ns.is_some() && previous.code == event.code
                });
                if !redundant {
                    failures.push(event);
                }
            }
        }
    }
    let receipt = accepted
        .map(|raw| verify_received_receipt(&summary["accepted"], raw, &observed_frames))
        .transpose()?;
    if let Some(value) = &receipt {
        context.generations.insert(value.clone());
    }
    let generation_conflict = context.generations.len() > 1;
    let accepted = receipt.is_some() && !generation_conflict && failures.is_empty();
    let first_known = failures
        .iter()
        .position(|e| e.code != FailureCode::StageRefused && e.code != FailureCode::Unknown);
    let outcome = if accepted {
        Outcome::RecordedAccepted
    } else if failure.is_object() && first_known.is_some() && !generation_conflict {
        Outcome::Failed
    } else {
        Outcome::Unknown
    };
    let first_failure = first_known.map(|i| failures.remove(i));
    let evidence = [
        ("EXECUTION.json", Some(execution)),
        ("EXECUTION-STARTED.json", launcher_marker),
        ("profile-frames.ndjson", frame_log),
        ("profile-diagnostic.log", diagnostic),
        ("accepted-primary.json", input.accepted),
    ]
    .into_iter()
    .filter_map(|(file, bytes)| bytes.map(|raw| reference(file, None, raw)))
    .collect();
    Ok(Replay {
        commit: commit.into(),
        run: run.into(),
        generation: (!generation_conflict)
            .then(|| context.generations.into_iter().next())
            .flatten(),
        generation_conflict,
        outcome,
        outer_phase: failure["phase"].as_str().map(str::to_owned),
        launcher_marker_present: launcher_marker.is_some(),
        supervisor_pid: observed_frames.native_pid,
        observed_exit: observed_frames.exit,
        cuda_row_receipt_verified: accepted,
        first_failure,
        later_failures: failures,
        release_reported: summary["released"].as_bool(),
        release_errors: summary["release_errors"].as_array().map_or(0, Vec::len),
        evidence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn replay_error(lines: &[u8]) -> Replay {
        let execution = serde_json::to_vec(&json!({
            "stage": "warm", "sha": "a".repeat(40), "run": "b".repeat(16),
            "FULL_RUN_ALLOWED": false, "full_run_started": false,
            "error": {"phase": "protected fragment delivery", "detail": "Error: unconfirmed"},
            "released": true, "release_errors": [],
        }))
        .unwrap();
        replay(ArchivedAttempt {
            execution: &execution,
            launcher_marker: None,
            frames: None,
            diagnostic: Some(lines),
            accepted: None,
        })
        .unwrap()
    }

    #[test]
    fn drivers_generic_error_does_not_hide_a_refresh_failure() {
        let report = replay_error(
            br#"
{"appcontainer_launch":true,"action":"assemble-short","pid":123}
{"appcontainer_terminal":true,"pid":123,"exit":0,"job_drained":true,"job_active":0}
Error: Custom { kind: TimedOut, error: "GPU telemetry deadline (NVML refresh deadline)" }
Error: Custom { kind: Other, error: "invalid lab stage" }"#,
        );
        let first = report.first_failure.unwrap();
        assert_eq!(first.code, FailureCode::GpuRefreshDeadline);
        assert_eq!(first.phase, Phase::AfterPagesBeforeCudaFrame);
        assert_eq!(report.later_failures[0].code, FailureCode::StageRefused);
        assert!(!report.cuda_row_receipt_verified);
    }

    #[test]
    fn chained_frame_record_cannot_be_edited() {
        let payload = r#"{"schema":3,"mono_ns":"1","journal_seq":0,"previous_sha256":null}"#;
        let signed = format!(
            "{},\"record_sha256\":\"{}\"}}",
            payload.strip_suffix('}').unwrap(),
            hex(&hash(payload.as_bytes()))
        );
        assert!(frames(signed.as_bytes()).is_ok());
        let changed = signed.replace("\"mono_ns\":\"1\"", "\"mono_ns\":\"2\"");
        assert!(frames(changed.as_bytes()).is_err());
    }

    #[test]
    fn generic_cleanup_does_not_establish_a_primary_cause() {
        let report = replay_error(b"Error: invalid lab stage\n");
        assert!(report.first_failure.is_none());
        assert_eq!(report.later_failures.len(), 1);
    }
}
