//! Offline review of a before-load Dioxus calibration. It carries no UI gate credit.

use super::p95;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, io};

const WINDOW_MS: u64 = 10_000;
const STEP_MS: u64 = 250;
const COUNT: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Anchors {
    pub report_sha256: String,
    pub events_sha256: String,
    pub window_pid: u32,
    pub qpc_frequency: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Report {
    kind: String,
    mode: String,
    window_pid: u32,
    qpc_frequency: u64,
    qpc_zero: u64,
    qpc_finished: u64,
    evidence_event_count: usize,
    window_ms: u64,
    step_ms: u64,
    load_dispatched: bool,
    stop_exercised: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Event {
    sequence: usize,
    action: String,
    marker: String,
    digit: Option<u8>,
    scroll_back: Option<bool>,
    scheduled_qpc: u64,
    ingress_qpc: u64,
    handler_qpc: u64,
    dom_qpc: u64,
    displayed_qpc: u64,
}

#[derive(Serialize)]
pub struct Checked {
    window_pid: u32,
    events_verified: usize,
    first_to_last_planned_ms: u64,
    p95_ms: super::Timing,
    ui_gate_credit: bool,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn planned(event: &Event) -> bool {
    let sequence = event.sequence;
    match sequence % 3 {
        0 => {
            event.action == "edit"
                && event.digit == Some((sequence % 10) as u8)
                && event.scroll_back.is_none()
        }
        1 => event.action == "panel" && event.digit.is_none() && event.scroll_back.is_none(),
        _ => {
            event.action == "scroll"
                && event.digit.is_none()
                && event.scroll_back == Some(sequence % 6 == 5)
        }
    }
}

pub fn review(report: &[u8], events: &[u8], expected: &Anchors) -> io::Result<Checked> {
    if crate::hex(&crate::hash(report)) != expected.report_sha256
        || crate::hex(&crate::hash(events)) != expected.events_sha256
    {
        return Err(invalid(
            "Dioxus calibration files differ from their external digests",
        ));
    }
    let report: Report = serde_json::from_slice(report)?;
    if report.kind != "workspace-dioxus-calibration"
        || report.mode != "before-load"
        || report.window_pid == 0
        || report.window_pid != expected.window_pid
        || report.qpc_frequency == 0
        || report.qpc_frequency != expected.qpc_frequency
        || report.qpc_zero == 0
        || report
            .qpc_frequency
            .checked_mul(10)
            .and_then(|length| report.qpc_zero.checked_add(length))
            .is_none_or(|planned_end| report.qpc_finished < planned_end)
        || report.evidence_event_count != COUNT
        || report.window_ms != WINDOW_MS
        || report.step_ms != STEP_MS
        || report.load_dispatched
        || report.stop_exercised
    {
        return Err(invalid(
            "Dioxus calibration identity, clock or plan differs",
        ));
    }
    if !events.ends_with(b"\n") || events.len() > 64 * 1024 {
        return Err(invalid(
            "Dioxus calibration ended with an incomplete event stream",
        ));
    }
    let text = std::str::from_utf8(events).map_err(io::Error::other)?;
    let observations = text
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<Event>, _>>()?;
    if observations.len() != COUNT {
        return Err(invalid("Dioxus calibration missed a scheduled input"));
    }
    let mut markers = BTreeSet::new();
    let mut event_loop = Vec::new();
    let mut dom = Vec::new();
    let mut render = Vec::new();
    let milliseconds = |delta| delta as f64 * 1000.0 / report.qpc_frequency as f64;
    for (index, event) in observations.into_iter().enumerate() {
        let grid = |slot: usize| {
            let offset =
                u128::from(report.qpc_frequency) * slot as u128 * u128::from(STEP_MS) / 1000;
            report.qpc_zero.checked_add(offset.try_into().ok()?)
        };
        let marker = u64::from_str_radix(&event.marker, 16).ok();
        if event.sequence != index
            || !planned(&event)
            || !marker
                .is_some_and(|id| id != 0 && id != u64::MAX && event.marker == format!("{id:016x}"))
            || !markers.insert(event.marker)
            || grid(index) != Some(event.scheduled_qpc)
            || grid(index + 1).is_none_or(|next| event.displayed_qpc >= next)
            || [
                event.scheduled_qpc,
                event.ingress_qpc,
                event.handler_qpc,
                event.dom_qpc,
                event.displayed_qpc,
            ]
            .windows(2)
            .any(|pair| pair[0] > pair[1])
        {
            return Err(io::Error::other(format!(
                "Dioxus input, DOM or display witness differs at event {index}"
            )));
        }
        event_loop.push(milliseconds(event.ingress_qpc - event.scheduled_qpc));
        dom.push(milliseconds(event.dom_qpc - event.ingress_qpc));
        render.push(milliseconds(event.displayed_qpc - event.dom_qpc));
    }
    Ok(Checked {
        window_pid: report.window_pid,
        events_verified: COUNT,
        first_to_last_planned_ms: (COUNT as u64 - 1) * STEP_MS,
        p95_ms: super::Timing {
            event_loop: p95(event_loop),
            dom: p95(dom),
            render: p95(render),
        },
        ui_gate_credit: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_a_lost_handler_foreign_window_and_reused_display_marker() -> io::Result<()> {
        let report = serde_json::to_vec(&Report {
            kind: "workspace-dioxus-calibration".into(),
            mode: "before-load".into(),
            window_pid: 77,
            qpc_frequency: 1_000_000,
            qpc_zero: 1_000_000,
            qpc_finished: 11_000_050,
            evidence_event_count: COUNT,
            window_ms: WINDOW_MS,
            step_ms: STEP_MS,
            load_dispatched: false,
            stop_exercised: false,
        })?;
        let rows = (0..COUNT)
            .map(|sequence| {
                let scheduled_qpc = 1_000_000 + sequence as u64 * 250_000;
                Event {
                    sequence,
                    scheduled_qpc,
                    marker: format!("{:016x}", sequence + 1),
                    action: ["edit", "panel", "scroll"][sequence % 3].into(),
                    digit: (sequence % 3 == 0).then_some((sequence % 10) as u8),
                    scroll_back: (sequence % 3 == 2).then_some(sequence % 6 == 5),
                    ingress_qpc: scheduled_qpc + 2_000,
                    handler_qpc: scheduled_qpc + 6_000,
                    dom_qpc: scheduled_qpc + 10_000,
                    displayed_qpc: scheduled_qpc + 20_000,
                }
            })
            .collect::<Vec<_>>();
        let check = |rows: &[Event], pid| -> io::Result<Checked> {
            let mut raw = Vec::new();
            for row in rows {
                serde_json::to_writer(&mut raw, row)?;
                raw.push(b'\n');
            }
            review(
                &report,
                &raw,
                &Anchors {
                    report_sha256: crate::hex(&crate::hash(&report)),
                    events_sha256: crate::hex(&crate::hash(&raw)),
                    window_pid: pid,
                    qpc_frequency: 1_000_000,
                },
            )
        };
        let checked = check(&rows, 77)?;
        assert_eq!(checked.first_to_last_planned_ms, 7750);
        assert_eq!(checked.p95_ms.render, 10.0);
        assert!(!checked.ui_gate_credit);
        assert!(check(&rows[..31], 77).is_err());
        assert!(check(&rows, 78).is_err());
        let mut altered = rows.clone();
        altered[1].marker = rows[0].marker.clone();
        assert!(check(&altered, 77).is_err());
        let mut altered = rows;
        altered[2].dom_qpc = altered[2].displayed_qpc + 1;
        assert!(check(&altered, 77).is_err());
        Ok(())
    }
}
