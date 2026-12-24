//! Derive UI measurements from the Windows QA window's compositor trace.
use super::work::WorkAnchor;
use crate::{hash, hex, parse_id, ui_qualification};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, io};

const CLOCK: &str = "windows-qpc-dxgi-output";
const WINDOW_MS: u64 = 10_000;
const STEP_MS: u64 = 250;

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayAnchor {
    pub trace_sha256: String,
    pub observer_sha256: String,
    pub session: String,
    pub qpc_frequency: u64,
    pub clock_error_ns: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Trace {
    schema: u8,
    clock: String,
    observer_sha256: String,
    generation: String,
    session: String,
    window_pid: u32,
    qpc_frequency: u64,
    windows: Vec<Window>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Window {
    state: String,
    start_qpc: u64,
    end_qpc: u64,
    events: Vec<Event>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Event {
    sequence: usize,
    action: String,
    dom_marker: String,
    displayed_marker: String,
    scheduled_qpc: u64,
    ingress_qpc: u64,
    handler_qpc: u64,
    dom_qpc: u64,
    displayed_qpc: u64,
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

pub(super) fn marker(value: &str) -> bool {
    u64::from_str_radix(value, 16)
        .is_ok_and(|id| id != 0 && id != u64::MAX && value == format!("{id:016x}"))
}

/// Rebuild the four windows from the externally anchored capture. This
/// does not confer UI credit without the signed CUDA intervals and Stop.
pub fn windows(raw: &[u8], expected: &WorkAnchor) -> io::Result<Vec<Value>> {
    let anchor = expected
        .display
        .as_ref()
        .ok_or_else(|| invalid("independent Dioxus display trace anchor missing"))?;
    if hex(&hash(raw)) != anchor.trace_sha256
        || !parse_id(&anchor.observer_sha256).is_ok_and(|pin| hex(&pin) == anchor.observer_sha256)
        || !super::session(&json!(anchor.session))
        || anchor.qpc_frequency == 0
        || expected.qpc_zero_ns == 0
        || anchor.clock_error_ns < 1_000_000_000_u64.div_ceil(anchor.qpc_frequency)
    {
        return Err(invalid("Dioxus display trace or clock anchor differs"));
    }
    let trace: Trace = serde_json::from_slice(raw)?;
    if trace.schema != 1
        || trace.clock != CLOCK
        || trace.observer_sha256 != anchor.observer_sha256
        || trace.generation != expected.cuda.generation
        || trace.session != anchor.session
        || trace.window_pid == 0
        || trace.window_pid != expected.window_pid
        || trace.qpc_frequency != anchor.qpc_frequency
        || trace.windows.len() != super::WINDOWS.len()
    {
        return Err(invalid("Dioxus display trace scope or observer differs"));
    }
    let relative_ms = |ticks: u64| {
        let absolute: u64 = (u128::from(ticks) * 1_000_000_000 / u128::from(trace.qpc_frequency))
            .try_into()
            .map_err(io::Error::other)?;
        absolute
            .checked_sub(expected.qpc_zero_ns)
            .filter(|elapsed| *elapsed <= 1_500_000_000_000)
            .map(|elapsed| elapsed as f64 / 1_000_000.0)
            .ok_or_else(|| invalid("Dioxus display sample outside the scoped QPC epoch"))
    };
    let mut seen_markers = BTreeSet::new();
    let mut previous_end = 0;
    let mut windows = Vec::new();
    for (window, state) in trace.windows.iter().zip(super::WINDOWS) {
        let start = relative_ms(window.start_qpc)?;
        let grid = |slot_ms: u64| {
            let offset = u128::from(trace.qpc_frequency) * u128::from(slot_ms) / 1000;
            window.start_qpc.checked_add(offset.try_into().ok()?)
        };
        let Some(end) = grid(WINDOW_MS) else {
            return Err(invalid("invalid Dioxus window deadline"));
        };
        if window.state != state
            || window.start_qpc < previous_end
            || window.end_qpc < end
            || window.events.len() != ui_qualification::COUNT
        {
            return Err(invalid(format!(
                "Dioxus {state} window differs from the registered grid"
            )));
        }
        relative_ms(window.end_qpc)?;
        previous_end = window.end_qpc;
        let mut events = Vec::new();
        for (index, event) in window.events.iter().enumerate() {
            let delta = index as u64 * STEP_MS;
            if event.sequence != index
                || event.action != super::ACTIONS[index % super::ACTIONS.len()]
                || event.dom_marker != event.displayed_marker
                || !marker(&event.dom_marker)
                || !seen_markers.insert(&event.dom_marker)
                || grid(delta) != Some(event.scheduled_qpc)
                || grid(delta + STEP_MS).is_none_or(|next| event.displayed_qpc >= next)
                || [
                    event.scheduled_qpc,
                    event.ingress_qpc,
                    event.handler_qpc,
                    event.dom_qpc,
                    event.displayed_qpc,
                ]
                .windows(2)
                .any(|times| times[0] > times[1])
            {
                return Err(invalid(format!(
                    "invalid Dioxus {state} display event {index}"
                )));
            }
            events.push(json!({
                "action": event.action,
                "seq": index,
                "pid": trace.window_pid,
                "session": trace.session,
                "generation": trace.generation,
                "lost": false,
                "scheduled_ms": start + delta as f64,
                "ingress_ms": relative_ms(event.ingress_qpc)?,
                "handler_ms": relative_ms(event.handler_qpc)?,
                "dom_ms": relative_ms(event.dom_qpc)?,
                "render_ms": relative_ms(event.displayed_qpc)?,
                "render_observation": "presentation_feedback",
            }));
        }
        windows.push(json!({
            "state": state,
            "start_ms": start,
            "duration_ms": WINDOW_MS,
            "step_ms": STEP_MS,
            "clock_error_ms": anchor.clock_error_ns as f64 / 1_000_000.0,
            "scheduled_events": events.len(),
            "events": events,
        }));
    }
    Ok(windows)
}

pub fn verify(raw: &[u8], ui: &Value, expected: &WorkAnchor) -> io::Result<()> {
    let measured = windows(raw, expected)?;
    let session = &expected
        .display
        .as_ref()
        .expect("verified display anchor")
        .session;
    if ui["windows"].as_array() != Some(&measured)
        || ui["session"] != *session
        || ui["generation"] != expected.cuda.generation
        || ui["window_pid"] != expected.window_pid
    {
        return Err(invalid(
            "Dioxus window summary disagrees with compositor evidence",
        ));
    }
    let under_load = measured
        .iter()
        .find(|window| window["state"] == "under-load")
        .ok_or_else(|| invalid("Dioxus under-load window missing"))?;
    verify_cadence(under_load, &ui["work"]["kernel_intervals"])?;
    Ok(())
}

fn verify_cadence(window: &Value, intervals: &Value) -> io::Result<()> {
    let events = window["events"]
        .as_array()
        .ok_or_else(|| invalid("Dioxus scheduled input events missing"))?;
    let spans = intervals
        .as_array()
        .filter(|spans| spans.len() == ui_qualification::COUNT)
        .ok_or_else(|| invalid("Dioxus cadence requires one CUDA interval per registered row"))?;
    let clock_error = super::timestamp(&window["clock_error_ms"])
        .ok_or_else(|| invalid("Dioxus cadence has no QPC error bound"))?;
    for (index, (event, span)) in events.iter().zip(spans).enumerate() {
        if !super::in_scoring(event, span, clock_error) {
            return Err(invalid(format!(
                "Dioxus input {index} is outside the signed CUDA interval for its row"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{short_campaign::CudaReceiptAnchor, short_pages::Selection};

    fn capture() -> (Trace, WorkAnchor) {
        let mut trace = Trace {
            schema: 1,
            clock: CLOCK.into(),
            observer_sha256: "7".repeat(64),
            generation: "19".into(),
            session: "fixture-ui-session".into(),
            window_pid: 131,
            qpc_frequency: 10_000_000,
            windows: Vec::new(),
        };
        for (ordinal, state) in super::super::WINDOWS.into_iter().enumerate() {
            let start = 10_000_000 + ordinal as u64 * 120_000_000;
            let mut window = Window {
                state: state.into(),
                start_qpc: start,
                end_qpc: start + 100_000_000,
                events: Vec::new(),
            };
            for sequence in 0..ui_qualification::COUNT {
                let scheduled = start + sequence as u64 * 2_500_000;
                let marker = format!("{:016x}", 1 + ordinal * ui_qualification::COUNT + sequence);
                window.events.push(Event {
                    sequence,
                    action: super::super::ACTIONS[sequence % 3].into(),
                    dom_marker: marker.clone(),
                    displayed_marker: marker,
                    scheduled_qpc: scheduled,
                    ingress_qpc: scheduled + 2_000,
                    handler_qpc: scheduled + 6_000,
                    dom_qpc: scheduled + 14_000,
                    displayed_qpc: scheduled + 130_000,
                });
            }
            trace.windows.push(window);
        }
        let expected = WorkAnchor {
            cuda: CudaReceiptAnchor {
                receipt_sha256: "1".repeat(64),
                generation: trace.generation.clone(),
                desktop: "2".repeat(64),
                route: "3".repeat(64),
                reference: "4".repeat(64),
                frame_key: "5".repeat(64),
                selection: Selection::ScoreUiQualificationV1,
            },
            window_pid: trace.window_pid,
            qpc_zero_ns: 1_000_000_000,
            display: Some(DisplayAnchor {
                trace_sha256: String::new(),
                observer_sha256: trace.observer_sha256.clone(),
                session: trace.session.clone(),
                qpc_frequency: trace.qpc_frequency,
                clock_error_ns: 300,
            }),
            stop: None,
        };
        (trace, expected)
    }

    fn pin(trace: &Trace, expected: &mut WorkAnchor) -> io::Result<Vec<u8>> {
        let raw = serde_json::to_vec(trace)?;
        expected.display.as_mut().unwrap().trace_sha256 = hex(&hash(&raw));
        Ok(raw)
    }

    #[test]
    fn four_dioxus_windows_are_derived_from_primary_qpc_samples() -> io::Result<()> {
        let (trace, mut expected) = capture();
        let raw = pin(&trace, &mut expected)?;
        let measured = windows(&raw, &expected)?;
        let spans = measured[2]["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| {
                let scheduled = event["scheduled_ms"].as_f64().unwrap();
                json!({"start_ms":scheduled,"end_ms":scheduled + 15.0})
            })
            .collect::<Vec<_>>();
        let mut ui = json!({
            "session": trace.session,
            "generation": trace.generation,
            "window_pid": trace.window_pid,
            "windows": measured,
            "work": {"kernel_intervals":spans},
        });
        ui = serde_json::from_slice(&serde_json::to_vec(&ui)?)?;
        verify(&raw, &ui, &expected)?;
        assert_eq!(ui["windows"][2]["events"][31]["scheduled_ms"], 31_750.0);
        let mut stale = ui.clone();
        stale["work"]["kernel_intervals"]
            .as_array_mut()
            .unwrap()
            .swap(0, 1);
        assert!(verify(&raw, &stale, &expected).is_err());
        let mut single = ui.clone();
        single["work"]["kernel_intervals"] = json!([{"start_ms":24_000,"end_ms":32_000}]);
        assert!(verify(&raw, &single, &expected).is_err());
        ui["windows"][2]["events"][0]["render_ms"] = json!(24_014.0);
        assert!(verify(&raw, &ui, &expected).is_err());
        let mut changed = raw.clone();
        changed.push(b' ');
        assert!(windows(&changed, &expected).is_err());
        Ok(())
    }

    #[test]
    fn rejects_lost_or_replayed_frame_and_wrong_window_clock_or_scope() -> io::Result<()> {
        let cases: &[fn(&mut Trace)] = &[
            |row| row.window_pid += 1,
            |row| row.qpc_frequency += 1,
            |row| row.session.push('0'),
            |row| row.windows.swap(0, 1),
            |row| {
                row.windows[2].events.pop();
            },
            |row| row.windows[2].events[0].dom_qpc = 1,
            |row| row.windows[2].events[0].displayed_marker = "0000000000000021".into(),
            |row| {
                let marker = row.windows[0].events[0].dom_marker.clone();
                row.windows[3].events[0].dom_marker = marker.clone();
                row.windows[3].events[0].displayed_marker = marker;
            },
            |row| row.windows[2].events[0].displayed_qpc = row.windows[2].events[1].scheduled_qpc,
        ];
        for change in cases {
            let (mut trace, mut expected) = capture();
            change(&mut trace);
            let raw = pin(&trace, &mut expected)?;
            assert!(windows(&raw, &expected).is_err());
        }
        Ok(())
    }
}
