//! Native inspection of the terminal Android transport receipt.
use crate::{
    bad,
    campaign_readiness::{ANDROID_WIRE_TRACE, Signed, signed_payload},
    check, parse_id,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;

const STAGES: [&str; 7] = [
    "tls_identity",
    "tls_server_config",
    "bind",
    "listening",
    "tcp_connected",
    "tls_authenticated",
    "exporter_bound",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expected {
    pub run: String,
    pub pin: String,
    pub subject: String,
    pub reservation: u64,
    #[serde(default)]
    pub exporter_binding: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NativeError {
    kind: String,
    os_error: Option<i32>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireTrace {
    pub schema: u8,
    pub run: String,
    pub subject: String,
    pub pid: u32,
    pub started_at_ms: u64,
    pub finished_elapsed_ms: u64,
    pub stages: Vec<(String, u64)>,
    pub rejected_sources: u64,
    pub reservation: u64,
    pub tls_rx: u64,
    pub tls_tx: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exporter_binding: Option<String>,
    pub ok: bool,
    error: Option<NativeError>,
}

#[derive(Serialize)]
pub struct WireOutcome {
    pub row: WireTrace,
    pub connected: bool,
    pub authenticated: bool,
}

fn valid_run(value: &str) -> bool {
    value.len() == 16
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn checked_trace(
    trace: WireTrace,
    observed: &Value,
    expected: &Expected,
) -> io::Result<WireOutcome> {
    check(
        trace.schema == 1
            && trace.run == expected.run
            && trace.subject == expected.subject
            && trace.reservation == expected.reservation,
    )?;
    check(
        trace.pid > 0
            && trace.started_at_ms > 0
            && trace.finished_elapsed_ms <= 900_000
            && trace.stages.len() <= STAGES.len(),
    )?;
    let mut last = 0;
    for (index, (stage, elapsed)) in trace.stages.iter().enumerate() {
        check(stage == STAGES[index] && last <= *elapsed && *elapsed <= trace.finished_elapsed_ms)?;
        last = *elapsed;
    }
    let connected = trace.stages.len() >= 5;
    let authenticated = trace.stages.len() >= 6;
    if let Some(binding) = &trace.exporter_binding {
        check(trace.stages.len() == STAGES.len() && crate::hex(&parse_id(binding)?) == *binding)?;
    }
    if let Some(expected) = &expected.exporter_binding {
        check(trace.exporter_binding.as_ref() == Some(expected))?;
    }
    let bytes = trace.tls_rx.checked_add(trace.tls_tx).ok_or_else(bad)?;
    check(
        bytes <= trace.reservation
            && (connected || bytes == 0)
            && (trace.rejected_sources == 0 || trace.stages.len() >= 4)
            && observed["wire_measured"].as_u64() == Some(bytes),
    )?;
    if trace.ok {
        check(
            trace.error.is_none()
                && trace.stages.len() == STAGES.len()
                && trace.tls_rx > 0
                && trace.tls_tx > 0,
        )?;
    } else {
        check(
            trace
                .error
                .as_ref()
                .is_some_and(|error| !error.kind.is_empty()),
        )?;
    }
    if observed["event"] == "terminal" {
        check(trace.ok && observed["exit"] == 0)?;
    }
    Ok(WireOutcome {
        row: trace,
        connected,
        authenticated,
    })
}

pub fn verify(observed: &Value, expected: &Expected) -> io::Result<WireOutcome> {
    check(valid_run(&expected.run) && expected.reservation > 0)?;
    for pin in [&expected.pin, &expected.subject] {
        check(crate::hex(&parse_id(pin)?) == *pin)?;
    }
    check(
        observed["run"] == expected.run
            && matches!(observed["event"].as_str(), Some("terminal" | "stopped"))
            && observed["wire_reserved"].as_u64() == Some(expected.reservation),
    )?;
    let signed: Signed = serde_json::from_value(observed["native_wire_receipt"].clone())?;
    let raw = signed_payload(&signed, &expected.pin, ANDROID_WIRE_TRACE)?;
    checked_trace(serde_json::from_slice(&raw)?, observed, expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn listener_only_is_a_signed_observation_without_a_connection_claim() {
        let expected = Expected {
            run: "abcdef0123456789".into(),
            pin: "a".repeat(64),
            subject: "b".repeat(64),
            reservation: 32768,
            exporter_binding: None,
        };
        let trace = json!({
            "schema": 1, "run": expected.run, "subject": expected.subject, "pid": 325,
            "started_at_ms": 200, "finished_elapsed_ms": 1000,
            "stages": [["tls_identity", 1], ["tls_server_config", 2], ["bind", 3], ["listening", 4]],
            "rejected_sources": 0, "reservation": expected.reservation, "tls_rx": 0, "tls_tx": 0,
            "ok": false, "error": {"kind": "TimedOut", "os_error": null},
        });
        let status = checked_trace(
            serde_json::from_value(trace.clone()).unwrap(),
            &json!({"event": "stopped", "wire_measured": 0}),
            &expected,
        )
        .unwrap();
        assert!(!status.connected && !status.authenticated);
        assert!(
            checked_trace(
                serde_json::from_value(trace).unwrap(),
                &json!({"event": "stopped", "wire_measured": 1}),
                &expected
            )
            .is_err()
        );
    }
}
