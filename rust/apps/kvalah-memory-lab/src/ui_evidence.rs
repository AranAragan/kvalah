//! Frozen MT01.3 Dioxus evidence checks. A software render callback is not presentation feedback.
pub mod calibration;
pub mod display;
pub mod presentation;
pub mod stopped;
pub mod work;

use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const WINDOWS: [&str; 4] = ["before", "before-repeat", "under-load", "after"];
const ACTIONS: [&str; 3] = ["edit", "panel", "scroll"];

fn timestamp(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite() && *v >= 0.)
}

fn number(value: &Value) -> bool {
    timestamp(value).is_some_and(|v| v.fract() == 0. && v <= 9_007_199_254_740_991.)
}

fn generation(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.parse::<u64>().is_ok_and(|n| n > 0 && n.to_string() == s))
}

fn ordered(values: &[Option<f64>]) -> bool {
    values.iter().all(Option::is_some) && values.windows(2).all(|pair| pair[0] <= pair[1])
}

fn times(values: &[&Value]) -> bool {
    let values: Vec<_> = values.iter().map(|value| timestamp(value)).collect();
    ordered(&values)
}

fn p95(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[(values.len() * 95).div_ceil(100) - 1]
}

fn in_scoring(event: &Value, span: &Value, uncertainty: f64) -> bool {
    match (
        timestamp(&event["ingress_ms"]),
        timestamp(&event["render_ms"]),
        timestamp(&span["start_ms"]),
        timestamp(&span["end_ms"]),
    ) {
        (Some(ingress), Some(render), Some(start), Some(end)) => {
            ingress - uncertainty >= start && render + uncertainty <= end
        }
        _ => false,
    }
}

#[derive(Debug, Serialize)]
pub struct Coverage {
    pub scheduled: usize,
    pub valid_intervals: usize,
    pub contained: usize,
}

fn coverage(events: &[Value], spans: &[Value], uncertainty: f64) -> Coverage {
    let eligible = events
        .iter()
        .filter(|event| times(&[&event["ingress_ms"], &event["render_ms"]]));
    Coverage {
        scheduled: events.len(),
        valid_intervals: eligible.clone().count(),
        contained: eligible
            .filter(|event| {
                spans
                    .iter()
                    .any(|span| in_scoring(event, span, uncertainty))
            })
            .count(),
    }
}

#[derive(Debug, Serialize)]
pub struct Problem {
    pub field: String,
    pub reason: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Timing {
    #[serde(rename = "loop")]
    pub event_loop: f64,
    pub render: f64,
    pub dom: f64,
}

#[derive(Debug, Default, Serialize)]
pub struct Assessment {
    pub accepted: bool,
    pub problems: Vec<Problem>,
    pub p95_ms: BTreeMap<&'static str, Timing>,
    pub under_load_coverage: Option<Coverage>,
}

impl Assessment {
    fn reject(&mut self, field: impl Into<String>, reason: &'static str) {
        self.problems.push(Problem {
            field: field.into(),
            reason,
        });
    }
}

fn pid(value: &Value) -> bool {
    number(value) && value.as_f64().is_some_and(|v| v > 0.)
}

fn session(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.is_empty())
}

fn event_matches(event: &Value, window: &Value, index: usize, start: f64, end: f64) -> bool {
    event["pid"] == window["window_pid"]
        && event["generation"] == window["generation"]
        && event["session"] == window["session"]
        && event["action"]
            .as_str()
            .is_some_and(|v| ACTIONS.contains(&v))
        && event["lost"] == false
        && event["seq"].as_f64() == Some(index as f64)
        && timestamp(&event["scheduled_ms"]) == Some(start + index as f64 * 250.)
        && times(&[
            &event["scheduled_ms"],
            &event["ingress_ms"],
            &event["handler_ms"],
            &event["dom_ms"],
            &event["render_ms"],
        ])
        && event["render_observation"] == "presentation_feedback"
        && timestamp(&event["render_ms"]).is_some_and(|render| render < end)
}

fn assess_window(
    result: &mut Assessment,
    document: &Value,
    state: &'static str,
    windows: &[Value],
    spans: Option<&[Value]>,
    previous_end: &mut f64,
) {
    let mut matching = windows.iter().filter(|row| row["state"] == state);
    let Some(window) = matching.next() else {
        result.reject(state, "observation window missing");
        return;
    };
    let window_values = timestamp(&window["start_ms"])
        .zip(timestamp(&window["clock_error_ms"]))
        .zip(window["events"].as_array());
    let Some(((start, uncertainty), events)) = window_values.filter(|((start, _), events)| {
        matching.next().is_none()
            && *start >= *previous_end
            && window["duration_ms"].as_f64() == Some(10_000.)
            && window["step_ms"].as_f64() == Some(250.)
            && (32..=40).contains(&events.len())
            && window["scheduled_events"].as_f64() == Some(events.len() as f64)
    }) else {
        result.reject(
            state,
            "expected one ordered 10 s window with 250 ms steps and at least 32 events",
        );
        return;
    };

    let problem_count = result.problems.len();
    let end = start + 10_000.;
    *previous_end = end;
    if let Some(spans) = spans {
        let before = matches!(state, "before" | "before-repeat");
        let overlap = if before {
            end + uncertainty > timestamp(&spans[0]["start_ms"]).unwrap_or_default()
        } else if state == "after" {
            start - uncertainty < timestamp(&spans[spans.len() - 1]["end_ms"]).unwrap_or_default()
        } else {
            false
        };
        if overlap {
            result.reject(state, "baseline or recovery overlaps scoring");
        }
        if state == "under-load" {
            result.under_load_coverage = Some(coverage(events, spans, uncertainty));
        }
    }

    let mut actions = BTreeSet::new();
    for (index, event) in events.iter().enumerate() {
        if !event_matches(event, document, index, start, end) {
            result.reject(
                format!("{state}.events[{index}]"),
                "input, handler, DOM and presentation must describe the same event",
            );
        } else if state == "under-load"
            && spans.is_none_or(|spans| {
                !spans
                    .iter()
                    .any(|span| in_scoring(event, span, uncertainty))
            })
        {
            result.reject(
                format!("{state}.events[{index}]"),
                "no measured overlap with CUDA scoring",
            );
        } else if let Some(action) = event["action"].as_str() {
            actions.insert(action);
        }
    }
    if actions.len() != ACTIONS.len() {
        result.reject(state, "edit, panel and scroll are required");
    }
    if result.problems.len() == problem_count {
        let measure = |from: &str, to: &str| {
            p95(events
                .iter()
                .filter_map(|v| Some(timestamp(&v[to])? - timestamp(&v[from])?))
                .collect())
        };
        result.p95_ms.insert(
            state,
            Timing {
                event_loop: measure("scheduled_ms", "ingress_ms"),
                render: measure("dom_ms", "render_ms"),
                dom: measure("ingress_ms", "dom_ms"),
            },
        );
    }
}

pub fn assess(document: &Value) -> Assessment {
    let mut result = Assessment::default();
    if !pid(&document["window_pid"])
        || !generation(&document["generation"])
        || !session(&document["session"])
    {
        result.reject(
            "window",
            "window identity, generation and session are required",
        );
    }
    let work = &document["work"];
    let spans = work["kernel_intervals"].as_array().filter(|spans| {
        !spans.is_empty()
            && spans.iter().all(|span| {
                timestamp(&span["start_ms"])
                    .zip(timestamp(&span["end_ms"]))
                    .is_some_and(|(start, end)| start < end)
            })
            && spans
                .windows(2)
                .all(|pair| timestamp(&pair[0]["end_ms"]) <= timestamp(&pair[1]["start_ms"]))
    });
    if !pid(&work["pid"])
        || work["pid"] == document["window_pid"]
        || work["generation"] != document["generation"]
        || work["session"] != document["session"]
        || spans.is_none()
    {
        result.reject("work", "scoring intervals for this session are required");
    }
    let windows = document["windows"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut end = 0.;
    for state in WINDOWS {
        assess_window(
            &mut result,
            document,
            state,
            windows,
            spans.map(Vec::as_slice),
            &mut end,
        );
    }
    if windows.len() != WINDOWS.len() {
        result.reject("windows", "unexpected or duplicate window");
    }
    let stop = &document["stop_probe"];
    if !pid(&stop["pid"])
        || !generation(&stop["generation"])
        || stop["generation"] == document["generation"]
        || !session(&stop["session"])
        || stop["session"] == document["session"]
        || stop["action"] != "stop"
        || stop["dispatched"] != true
        || stop["ack_generation"] != stop["generation"]
        || stop["result_commits"].as_f64() != Some(0.)
        || stop["render_observation"] != "presentation_feedback"
        || !times(&[
            &stop["ingress_ms"],
            &stop["handler_ms"],
            &stop["dom_ms"],
            &stop["render_ms"],
        ])
        || !times(&[
            &stop["handler_ms"],
            &stop["ack_ms"],
            &stop["terminal_ms"],
            &stop["quiescent_ms"],
            &stop["release_ms"],
        ])
    {
        result.reject(
            "stop_probe",
            "independent UI event and native Stop, terminal and release are required",
        );
    }
    if let (Some(before), Some(repeat), Some(load)) = (
        result.p95_ms.get("before"),
        result.p95_ms.get("before-repeat"),
        result.p95_ms.get("under-load"),
    ) {
        let deltas = [
            (
                "p95.loop",
                load.event_loop - before.event_loop,
                5_f64.max(0.1 * before.event_loop),
            ),
            (
                "p95.render",
                load.render - before.render,
                16.7_f64.max((before.render - repeat.render).abs()),
            ),
            (
                "p95.dom",
                load.dom - before.dom,
                5_f64
                    .max(0.1 * before.dom)
                    .max((before.dom - repeat.dom).abs()),
            ),
        ];
        for (field, delta, limit) in deltas {
            if delta > limit {
                result.reject(field, "frozen p95 limit exceeded");
            }
        }
    }
    result.accepted = result.problems.is_empty();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn short_gpu_sample_does_not_attest_an_entire_ui_window() {
        let events: Vec<_> = (0..40)
            .map(|i| {
                let at = i * 250;
                json!({"ingress_ms": at, "render_ms": at + 8})
            })
            .collect();
        let spans = [json!({"start_ms": 0, "end_ms": 375})];
        let result = coverage(&events, &spans, 0.);
        assert_eq!(
            (result.scheduled, result.valid_intervals, result.contained),
            (40, 40, 2)
        );
        assert!(
            !assess(&json!({"window_pid": 11, "generation": "4", "session": "fixture"})).accepted
        );
    }
}
