//! Receiver response milestones forwarded by the native supervisor.
use super::PEERS;
use kvalah_memory_lab::{
    ResponsePhase,
    stop_evidence::{ReceiverAnchor, ReviewedAck},
};
use kvalah_protocol::hash::sha256;
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, io};

#[derive(Serialize)]
pub(super) struct Trace {
    provider: String,
    pid: u32,
    marks: Vec<Mark>,
    #[serde(skip)]
    phase: ResponsePhase,
}

#[derive(Serialize)]
struct Mark {
    event: String,
    application_bytes: u64,
    observed_qpc_ns: u64,
    supervisor_received_qpc_ns: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    supervisor_boot_ms: Option<u64>,
    line_sha256: String,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

pub(super) fn record(
    traces: &mut BTreeMap<String, Trace>,
    event: &Value,
    generation: &str,
    line: &[u8],
) -> io::Result<bool> {
    let value = &event["observation"];
    let run = event["run"]
        .as_str()
        .filter(|run| !run.is_empty() && value["run"] == *run)
        .ok_or_else(|| invalid("fragment response run mismatch"))?;
    let provider = event["provider"]
        .as_str()
        .filter(|provider| PEERS.contains(provider))
        .ok_or_else(|| invalid("fragment response provider missing"))?;
    let pid = value["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
        .ok_or_else(|| invalid("fragment response PID missing"))?;
    let name = value["fragment_response_progress"]
        .as_str()
        .ok_or_else(|| invalid("fragment response marker missing"))?;
    let bytes = value["application_bytes"]
        .as_u64()
        .ok_or_else(|| invalid("fragment response byte count missing"))?;
    let (at, witnessed) = value["qpc_ns"]
        .as_u64()
        .zip(event["supervisor_received_qpc_ns"].as_u64())
        .filter(|(at, witnessed)| *at > 0 && at <= witnessed)
        .ok_or_else(|| invalid("fragment response QPC outside supervisor observation"))?;
    if event["generation"] != generation
        || value["generation"] != generation
        || value["sequence"] != 0
    {
        return Err(invalid("fragment response generation or sequence mismatch"));
    }
    let previous = traces.get(run);
    if previous.is_some_and(|trace| {
        trace.pid != pid
            || trace.provider != provider
            || trace.marks.last().is_some_and(|prior| {
                prior.observed_qpc_ns > at || prior.supervisor_received_qpc_ns > witnessed
            })
    }) {
        return Err(invalid("fragment response identity or order changed"));
    }
    let phase = ResponsePhase::advance(previous.map(|trace| trace.phase), name, bytes)?;
    let trace = traces.entry(run.into()).or_insert_with(|| Trace {
        provider: provider.into(),
        pid,
        marks: Vec::new(),
        phase,
    });
    trace.phase = phase;
    trace.marks.push(Mark {
        event: name.into(),
        application_bytes: bytes,
        observed_qpc_ns: at,
        supervisor_received_qpc_ns: witnessed,
        supervisor_boot_ms: event["boot_ms"].as_u64(),
        line_sha256: sha256(line).to_string(),
    });
    Ok(phase == ResponsePhase::AwaitingHead)
}

impl Trace {
    pub(super) fn stop_phase_ms(
        &self,
        expected: &ReceiverAnchor,
        ack: &ReviewedAck,
    ) -> io::Result<u64> {
        if self.pid != expected.pid || self.provider != expected.provider.name() {
            return Err(invalid("Stop receiver PID or provider changed"));
        }
        let (trigger, interruption) = match (ack.phase.as_str(), self.marks.as_slice()) {
            ("before-first-byte", [flushed, head_end])
                if head_end.event == "reply_head_interrupted"
                    && head_end.application_bytes == 0 =>
            {
                (flushed, head_end)
            }
            ("partial-frame", [_, _, first_body, body_end])
                if first_body.event == "first_body_read"
                    && body_end.event == "reply_body_interrupted" =>
            {
                (first_body, body_end)
            }
            _ => {
                return Err(invalid(
                    "Stop receiver lacks the measured interrupted response",
                ));
            }
        };
        let ingress_qpc = ack
            .clock
            .as_ref()
            .and_then(|clock| clock.ingress_qpc_ns.parse::<u64>().ok())
            .ok_or_else(|| invalid("wire Stop needs the original ingress QPC"))?;
        if trigger.supervisor_received_qpc_ns > ingress_qpc
            || ingress_qpc > interruption.observed_qpc_ns
        {
            return Err(invalid(
                "Stop ingress is outside the observed response phase",
            ));
        }
        trigger
            .supervisor_boot_ms
            .filter(|phase_ms| *phase_ms <= ack.ingress_ms)
            .ok_or_else(|| invalid("wire Stop trigger has no synchronized supervisor time"))
    }
}
