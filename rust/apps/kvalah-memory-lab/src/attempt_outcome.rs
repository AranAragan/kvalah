//! Format and verdict for versioned physical-attempt evidence.
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::io;

fn invalid(field: &'static str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("attempt evidence: {field}"),
    )
}

// An unknown observation is explicitly null in the v2 record.
fn nullable<'de, D, T>(parser: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(parser)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Facts {
    schema: u8,
    attempt: String,
    head: String,
    profile_digest: String,
    #[serde(deserialize_with = "nullable")]
    generation: Option<u64>,
    phase: String,
    expected: WorkOutcome,
    #[serde(deserialize_with = "nullable")]
    expected_reason: Option<String>,
    #[serde(deserialize_with = "nullable")]
    reason: Option<String>,
    #[serde(deserialize_with = "nullable")]
    runner_started: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    runner_exit: Option<i64>,
    #[serde(deserialize_with = "nullable")]
    native_exit: Option<i64>,
    stop_requested: bool,
    #[serde(deserialize_with = "nullable")]
    stop_exit: Option<i64>,
    timestamps_ns: Timestamps,
    #[serde(deserialize_with = "nullable")]
    answers: Option<u16>,
    expected_answers: u16,
    #[serde(deserialize_with = "nullable")]
    terminal_verified: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    artifact_present: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    artifact_verified: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    receipts_verified: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    quiescent: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    budget_settled: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    released: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Timestamps {
    #[serde(deserialize_with = "nullable")]
    runner_start: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    stop_requested: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    stop_ack: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    quiescent: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    release: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum WorkOutcome {
    Delivered,
    Failed,
    Refused,
    Stopped,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Cleanup {
    Failed,
    Unconfirmed,
    Confirmed,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
enum Verdict {
    Fail,
    Inconclusive,
    Pass,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Record {
    facts: Facts,
    work_outcome: WorkOutcome,
    cleanup_outcome: Cleanup,
    #[serde(deserialize_with = "nullable")]
    stop_ack_ns: Option<u64>,
    test_verdict: Verdict,
}

fn valid_key(value: &str, max: usize, numeric_start: bool) -> bool {
    let bytes = value.as_bytes();
    bytes.len() <= max
        && bytes.first().is_some_and(|byte| {
            byte.is_ascii_lowercase() || (numeric_start && byte.is_ascii_digit())
        })
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

fn valid_hex(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|ch| matches!(ch, b'0'..=b'9' | b'a'..=b'f'))
}

fn check(ok: bool, field: &'static str) -> io::Result<()> {
    if ok { Ok(()) } else { Err(invalid(field)) }
}

fn valid(facts: &Facts) -> io::Result<()> {
    check(facts.schema == 2, "schema")?;
    check(valid_key(&facts.attempt, 63, true), "attempt")?;
    check(valid_hex(&facts.head, 40), "head")?;
    check(valid_hex(&facts.profile_digest, 64), "profile_digest")?;
    check(valid_key(&facts.phase, 64, false), "phase")?;
    check(facts.expected != WorkOutcome::Unknown, "expected outcome")?;
    check(
        facts
            .reason
            .as_deref()
            .is_none_or(|value| valid_key(value, 64, false)),
        "reason",
    )?;
    check(
        facts
            .expected_reason
            .as_deref()
            .is_none_or(|value| valid_key(value, 64, false))
            && (facts.expected == WorkOutcome::Delivered || facts.expected_reason.is_some()),
        "expected reason",
    )?;
    check(facts.generation != Some(0), "generation")?;
    let times = &facts.timestamps_ns;
    check(
        times
            .stop_requested
            .zip(times.stop_ack)
            .is_none_or(|(start, end)| start <= end),
        "stop_ack",
    )?;
    check(
        times
            .quiescent
            .zip(times.release)
            .is_none_or(|(start, end)| start <= end),
        "release",
    )?;
    check(
        facts.stop_requested
            || (facts.stop_exit.is_none()
                && times.stop_requested.is_none()
                && times.stop_ack.is_none()),
        "unsent Stop",
    )?;
    check(
        facts.runner_started != Some(false)
            || (facts.runner_exit.is_none()
                && facts.native_exit.is_none()
                && times.runner_start.is_none()),
        "runner never started",
    )?;
    check(
        facts.artifact_verified != Some(true) || facts.artifact_present == Some(true),
        "verified artifact missing",
    )?;
    check(
        facts.terminal_verified != Some(true)
            || (facts.generation.is_some() && facts.runner_started == Some(true)),
        "unbound terminal",
    )?;
    check(
        facts.released != Some(true)
            || facts.generation.is_none()
            || (facts.quiescent == Some(true) && facts.budget_settled == Some(true)),
        "release proof",
    )?;
    check(
        (1..=512).contains(&facts.expected_answers),
        "expected answers",
    )?;
    check(
        facts
            .answers
            .is_none_or(|count| count <= facts.expected_answers),
        "answer count",
    )
}

pub fn classify(facts: Facts) -> io::Result<Record> {
    valid(&facts)?;
    let finished = facts.terminal_verified == Some(true)
        && facts.artifact_verified == Some(true)
        && facts.receipts_verified == Some(true)
        && facts.native_exit == Some(0)
        && facts.answers == Some(facts.expected_answers);
    let absent = facts.terminal_verified == Some(false) && facts.artifact_present == Some(false);
    let nonzero = |value: Option<i64>| value.is_some_and(|status| status != 0);
    let observed = if finished {
        WorkOutcome::Delivered
    } else if absent && facts.phase == "admission-refused" && facts.generation.is_none() {
        WorkOutcome::Refused
    } else if absent && facts.reason.as_deref() == Some("cancelled") && facts.stop_requested {
        WorkOutcome::Stopped
    } else if absent && (nonzero(facts.runner_exit) || nonzero(facts.native_exit)) {
        WorkOutcome::Failed
    } else {
        WorkOutcome::Unknown
    };
    let proofs = [facts.quiescent, facts.budget_settled, facts.released];
    let cleanup = if proofs.contains(&Some(false)) || nonzero(facts.stop_exit) {
        Cleanup::Failed
    } else if proofs.contains(&None) {
        Cleanup::Unconfirmed
    } else {
        Cleanup::Confirmed
    };
    let reason_agrees = facts.expected_reason.is_none() || facts.expected_reason == facts.reason;
    let verdict = match (cleanup, observed) {
        (Cleanup::Failed, _) => Verdict::Fail,
        (_, WorkOutcome::Unknown) => Verdict::Inconclusive,
        _ if observed != facts.expected || !reason_agrees => Verdict::Fail,
        _ if cleanup != Cleanup::Confirmed || facts.receipts_verified != Some(true) => {
            Verdict::Inconclusive
        }
        (_, WorkOutcome::Delivered) if facts.runner_exit != Some(0) => Verdict::Fail,
        _ => Verdict::Pass,
    };
    let stop_ack_ns = facts
        .timestamps_ns
        .stop_requested
        .zip(facts.timestamps_ns.stop_ack)
        .map(|(start, ack)| ack - start);
    Ok(Record {
        facts,
        work_outcome: observed,
        cleanup_outcome: cleanup,
        stop_ack_ns,
        test_verdict: verdict,
    })
}

pub fn verify(record: Record) -> io::Result<()> {
    check(record == classify(record.facts.clone())?, "changed verdict")
}

pub fn decode_legacy(ended: &Value, last_frame: &Value, origin: &str) -> io::Result<Value> {
    check(
        matches!(origin, "cycle-stop" | "observer-runner" | "unknown"),
        "legacy producer",
    )?;
    let native = match last_frame["state"].as_str() {
        Some("closed") => &last_frame["status"],
        Some("reconcile") => &last_frame["exit"],
        _ => &Value::Null,
    };
    Ok(serde_json::json!({
        "schema": 1,
        "runner_exit": if origin == "observer-runner" { &ended["status"] } else { &Value::Null },
        "stop_exit": if origin == "cycle-stop" { &ended["status"] } else { &Value::Null },
        "native_exit": native,
        "terminal_marker": ended["terminal"],
        "status_origin": origin,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Value {
        json!({
            "schema":2, "attempt":"trial-14", "head":"a".repeat(40), "profile_digest":"b".repeat(64),
            "generation":8, "phase":"finished", "expected":"delivered", "expected_reason":null,
            "reason":null, "runner_started":true, "runner_exit":0, "native_exit":0,
            "stop_requested":false, "stop_exit":null,
            "timestamps_ns":{"runner_start":null,"stop_requested":null,"stop_ack":null,"quiescent":null,"release":null},
            "answers":128, "expected_answers":128, "terminal_verified":true, "artifact_present":true,
            "artifact_verified":true, "receipts_verified":true, "quiescent":true, "budget_settled":true,
            "released":true
        })
    }

    fn assess(value: Value) -> io::Result<Record> {
        classify(serde_json::from_value(value)?)
    }

    #[test]
    fn delivery_needs_the_terminal_artifact_answers_and_receipts() -> io::Result<()> {
        assert_eq!(assess(fixture())?.test_verdict, Verdict::Pass);
        for (key, value) in [
            ("terminal_verified", Value::Null),
            ("answers", json!(127)),
            ("artifact_verified", Value::Null),
            ("receipts_verified", Value::Bool(false)),
        ] {
            let mut changed = fixture();
            changed[key] = value;
            assert_eq!(assess(changed)?.test_verdict, Verdict::Inconclusive);
        }
        Ok(())
    }

    #[test]
    fn outcome_and_cleanup_each_have_a_separate_verdict() -> io::Result<()> {
        let mut failed = fixture();
        for (key, value) in [
            ("terminal_verified", json!(false)),
            ("artifact_present", json!(false)),
            ("artifact_verified", json!(false)),
            ("runner_exit", json!(1)),
            ("native_exit", json!(1)),
            ("stop_requested", json!(true)),
            ("stop_exit", json!(0)),
            ("answers", json!(34)),
            ("reason", json!("no-replica")),
        ] {
            failed[key] = value;
        }
        let case = assess(failed.clone())?;
        assert_eq!(
            (case.work_outcome, case.cleanup_outcome, case.test_verdict),
            (WorkOutcome::Failed, Cleanup::Confirmed, Verdict::Fail)
        );
        failed["expected"] = json!("failed");
        failed["expected_reason"] = json!("no-replica");
        assert_eq!(assess(failed.clone())?.test_verdict, Verdict::Pass);
        failed["reason"] = json!("tls-setup");
        assert_eq!(assess(failed)?.test_verdict, Verdict::Fail);

        let mut delivered = fixture();
        delivered["runner_exit"] = json!(1);
        delivered["stop_requested"] = json!(true);
        delivered["stop_exit"] = json!(1);
        let case = assess(delivered)?;
        assert_eq!(
            (case.work_outcome, case.cleanup_outcome, case.test_verdict),
            (WorkOutcome::Delivered, Cleanup::Failed, Verdict::Fail)
        );
        Ok(())
    }

    #[test]
    fn matches_refusal_and_stop_with_its_own_observation_and_ack() -> io::Result<()> {
        let mut refused = fixture();
        for (key, value) in [
            ("generation", Value::Null),
            ("phase", json!("admission-refused")),
            ("expected", json!("refused")),
            ("expected_reason", json!("denied")),
            ("reason", json!("denied")),
            ("runner_started", json!(false)),
            ("runner_exit", Value::Null),
            ("native_exit", Value::Null),
            ("terminal_verified", json!(false)),
            ("answers", json!(0)),
            ("artifact_present", json!(false)),
            ("artifact_verified", json!(false)),
        ] {
            refused[key] = value;
        }
        let case = assess(refused)?;
        assert_eq!(
            (case.work_outcome, case.test_verdict),
            (WorkOutcome::Refused, Verdict::Pass)
        );

        let mut stopped = fixture();
        for (key, value) in [
            ("expected", json!("stopped")),
            ("expected_reason", json!("cancelled")),
            ("reason", json!("cancelled")),
            ("runner_exit", json!(1)),
            ("stop_requested", json!(true)),
            ("stop_exit", json!(0)),
            ("native_exit", json!(1)),
            ("terminal_verified", json!(false)),
            ("artifact_present", json!(false)),
            ("artifact_verified", json!(false)),
            ("answers", json!(0)),
        ] {
            stopped[key] = value;
        }
        stopped["timestamps_ns"]["stop_requested"] = json!(101);
        stopped["timestamps_ns"]["stop_ack"] = json!(110);
        stopped["timestamps_ns"]["quiescent"] = json!(500);
        stopped["timestamps_ns"]["release"] = json!(600);
        let case = assess(stopped.clone())?;
        assert_eq!(case.stop_ack_ns, Some(9));
        assert_eq!(
            (case.work_outcome, case.test_verdict),
            (WorkOutcome::Stopped, Verdict::Pass)
        );
        stopped["quiescent"] = Value::Null;
        stopped["budget_settled"] = Value::Null;
        stopped["released"] = Value::Null;
        assert_eq!(assess(stopped.clone())?.test_verdict, Verdict::Inconclusive);
        stopped["timestamps_ns"]["stop_ack"] = json!(100);
        assert!(
            assess(stopped)
                .unwrap_err()
                .to_string()
                .contains("stop_ack")
        );
        Ok(())
    }

    #[test]
    fn refuses_missing_nullable_fields_unbound_terminal_and_edited_verdict() -> io::Result<()> {
        let mut malformed = fixture();
        malformed.as_object_mut().unwrap().remove("stop_exit");
        assert!(
            assess(malformed)
                .unwrap_err()
                .to_string()
                .contains("stop_exit")
        );

        let mut foreign = fixture();
        foreign["generation"] = Value::Null;
        assert!(
            assess(foreign)
                .unwrap_err()
                .to_string()
                .contains("unbound terminal")
        );

        let mut recorded = assess(fixture())?;
        recorded.test_verdict = Verdict::Fail;
        assert!(
            verify(recorded)
                .unwrap_err()
                .to_string()
                .contains("changed verdict")
        );
        Ok(())
    }

    #[test]
    fn historical_stop_codes_do_not_substitute_for_the_runner_result() -> io::Result<()> {
        let ended = json!({"status":0,"terminal":false});
        let frame = json!({"state":"reconcile","exit":1});
        let actual = decode_legacy(&ended, &frame, "cycle-stop")?;
        assert_eq!(actual["native_exit"], 1);
        assert_eq!(actual["stop_exit"], 0);
        assert!(actual["runner_exit"].is_null());
        assert!(decode_legacy(&ended, &frame, "unknown")?["stop_exit"].is_null());
        assert!(decode_legacy(&ended, &frame, "guessed").is_err());
        Ok(())
    }
}
