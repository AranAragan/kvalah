//! Verify the separate Dioxus Stop from original window and native events.
use crate::{hash, hex, parse_id};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io};

const TRACE: &str = "ui-stop-trace.json";
const TRIGGER: &str = "STOP-TRIGGER.json";
const REQUEST: &str = "UI-STOP-REQUESTED.json";
const NATIVE: &str = "UI-STOP-NATIVE.json";
const ACK: &str = "native-stop-ack.json";
const MILESTONES: [(&str, &str); 4] = [
    ("owner-terminal.json", "terminal"),
    ("owner-quiescent.json", "quiescent"),
    ("owner-settled.json", "settled"),
    ("owner-release.json", "release"),
];

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StopAnchor {
    pub scope: String,
    pub generation: String,
    pub session: String,
    pub window_pid: u32,
    pub observer_sha256: String,
    pub config: String,
    pub consent: String,
    pub qpc_zero_ns: u64,
    pub sources: BTreeMap<String, String>,
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn decimal(value: &Value) -> Option<u64> {
    let encoded = value.as_str()?;
    encoded
        .parse::<u64>()
        .ok()
        .filter(|n| n.to_string() == encoded)
}

fn read_member(
    scope: &StopAnchor,
    member: &str,
    read: &mut impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> io::Result<Value> {
    let data = read(member)?;
    if scope.sources.get(member) != Some(&hex(&hash(&data))) {
        return Err(invalid(format!("Dioxus Stop source changed ({member})")));
    }
    crate::pilot_score::parse_unique_json(&data)
}

/// Comparison against the causally linked Stop, its original ACK and the
/// supervisor's distinct terminal, empty Job, settlement and release events.
pub fn verify(
    expected: &StopAnchor,
    ui: &Value,
    mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    if expected.sources.len() != 5 + MILESTONES.len()
        || expected.qpc_zero_ns == 0
        || expected.window_pid == 0
        || !super::generation(&json!(expected.generation))
        || !super::session(&json!(expected.session))
        || expected.generation == ui["generation"]
        || expected.session == ui["session"]
        || [
            &expected.scope,
            &expected.observer_sha256,
            &expected.config,
            &expected.consent,
        ]
        .into_iter()
        .any(|pin| !parse_id(pin).is_ok_and(|id| hex(&id) == *pin))
    {
        return Err(invalid("Dioxus Stop scope or source roster differs"));
    }
    let trace = read_member(expected, TRACE, &mut read)?;
    let trigger = read_member(expected, TRIGGER, &mut read)?;
    let request = read_member(expected, REQUEST, &mut read)?;
    let native = read_member(expected, NATIVE, &mut read)?;
    for value in [&trace, &trigger, &request, &native] {
        if value["schema"] != 1
            || value["scope"] != expected.scope
            || value["session"] != expected.session
            || value["generation"] != expected.generation
            || value["window_pid"] != expected.window_pid
        {
            return Err(invalid(
                "Dioxus Stop was recorded by a different window or generation",
            ));
        }
    }
    let frequency = trace["qpc_frequency"]
        .as_u64()
        .filter(|frequency| *frequency > 0 && trigger["qpc_frequency"] == *frequency)
        .ok_or_else(|| invalid("Dioxus Stop QPC frequency differs"))?;
    let event = &trace["event"];
    let raw_markers = (
        event["dom_marker"].as_str(),
        event["displayed_marker"].as_str(),
    );
    if trace["observer_sha256"] != expected.observer_sha256
        || trace["clock"] != "windows-qpc-dxgi-output"
        || event["action"] != "stop"
        || event["sequence"] != 0
        || trace["trigger_qpc"] != trigger["start_qpc"]
        || event["ingress_qpc"] != request["ingress_qpc"]
        || event["handler_qpc"] != request["handler_qpc"]
        || native["ui_request_sha256"].as_str() != expected.sources.get(REQUEST).map(String::as_str)
        || event["dom_marker"] != request["marker"]
        || !matches!(raw_markers, (Some(dom), Some(displayed)) if dom == displayed && super::display::marker(dom))
    {
        return Err(invalid(
            "Dioxus Stop input, handler, compositor or relay differs",
        ));
    }
    let native_result = &native["native_stop"];
    let ack = read_member(expected, ACK, &mut read)?;
    if native_result["generation"] != expected.generation
        || native_result["observed"] != "dispatched"
        || native_result["already_requested"] != false
        || native_result["acknowledgement_sha256"].as_str()
            != expected.sources.get(ACK).map(String::as_str)
        || ack["schema"] != 1
        || ack["clock"] != "windows-kernel-uptime-ms"
        || ack["generation"] != expected.generation
        || ack["config"] != expected.config
        || ack["consent"] != expected.consent
        || ack["revocation_persisted"] != true
        || ack["phase_observed"] != "dispatched"
        || ack["ingress_ms"]
            .as_u64()
            .zip(ack["ack_ms"].as_u64())
            .is_none_or(|(start, ack)| start > ack)
    {
        return Err(invalid(
            "Dioxus Stop lacks the original matching native ACK",
        ));
    }
    let ticks_ns = |field: &Value| -> io::Result<u64> {
        let raw = field
            .as_u64()
            .ok_or_else(|| invalid("Dioxus Stop QPC sample missing"))?;
        (u128::from(raw) * 1_000_000_000 / u128::from(frequency))
            .try_into()
            .map_err(io::Error::other)
    };
    let [trigger_ns, scheduled, ingress, handler, dom, rendered] = [
        &trigger["start_qpc"],
        &event["scheduled_qpc"],
        &event["ingress_qpc"],
        &event["handler_qpc"],
        &event["dom_qpc"],
        &event["displayed_qpc"],
    ]
    .map(ticks_ns);
    let timeline = [trigger_ns?, scheduled?, ingress?, handler?, dom?, rendered?];
    let [_, _, ingress, handler, dom, rendered] = timeline;
    let native_ingress = decimal(&native_result["native_ingress_qpc_ns"])
        .ok_or_else(|| invalid("UI Stop relay lacks its native ingress"))?;
    let persisted = decimal(&native_result["ack_persisted_qpc_ns"])
        .ok_or_else(|| invalid("UI Stop relay lacks its native ACK time"))?;
    if timeline.windows(2).any(|pair| pair[0] > pair[1])
        || handler > native_ingress
        || native_ingress > persisted
    {
        return Err(invalid(
            "Dioxus Stop clocks do not establish a UI-originated command",
        ));
    }
    let mut times = Vec::new();
    let mut root = None;
    let mut owner = None;
    for (member, stage) in MILESTONES {
        let milestone = read_member(expected, member, &mut read)?;
        let pid = milestone["root_pid"]
            .as_u64()
            .filter(|pid| *pid > 0 && *pid != u64::from(expected.window_pid))
            .ok_or_else(|| invalid("missing separate owned Desktop PID"))?;
        let at =
            decimal(&milestone["qpc_ns"]).ok_or_else(|| invalid("missing Stop milestone time"))?;
        if milestone["schema"] != 1
            || milestone["stage"] != stage
            || milestone["generation"] != expected.generation
            || root.is_some_and(|root| pid != root)
            || at < *times.last().unwrap_or(&persisted)
            || (stage == "terminal" && milestone["exit_success"] != false)
        {
            return Err(invalid(format!("Dioxus Stop native {stage} differs")));
        }
        if matches!(stage, "settled" | "release") {
            let generation = milestone["owner_generation"]
                .as_u64()
                .filter(|id| *id > 0)
                .ok_or_else(|| invalid("Stop owner generation missing"))?;
            if owner.is_some_and(|owner| generation != owner) {
                return Err(invalid("Dioxus Stop released another resource owner"));
            }
            owner = Some(generation);
        }
        root = Some(pid);
        times.push(at);
    }
    let ms = |ns: u64| {
        ns.checked_sub(expected.qpc_zero_ns)
            .filter(|elapsed| *elapsed <= 1_500_000_000_000)
            .map(|ns| ns as f64 / 1_000_000.0)
            .ok_or_else(|| invalid("UI Stop time falls outside the independently bound epoch"))
    };
    let expected_summary = json!({
        "generation":expected.generation,"session":expected.session,"pid":expected.window_pid,
        "action":"stop","dispatched":true,"ack_generation":expected.generation,"result_commits":0,
        "render_observation":"presentation_feedback",
        "ingress_ms":ms(ingress)?,"handler_ms":ms(handler)?,"dom_ms":ms(dom)?,
        "render_ms":ms(rendered)?,"ack_ms":ms(persisted)?,"terminal_ms":ms(times[0])?,
        "quiescent_ms":ms(times[1])?,"release_ms":ms(times[3])?,
    });
    if ui["stop_probe"] != expected_summary {
        return Err(invalid(
            "Dioxus Stop summary differs from the primary scope and clocks",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> io::Result<(StopAnchor, Value, BTreeMap<String, Vec<u8>>)> {
        let scope = "1".repeat(64);
        let observer = "2".repeat(64);
        let config = "3".repeat(64);
        let consent = "4".repeat(64);
        let marker = "feb13459ab005637";
        let ack = serde_json::to_vec(&json!({
            "schema":1,"clock":"windows-kernel-uptime-ms","generation":"41",
            "config":config,"consent":consent,"revocation_persisted":true,
            "phase_observed":"dispatched","ingress_ms":500,"ack_ms":502
        }))?;
        let request = serde_json::to_vec(&json!({
            "schema":1,"scope":scope,"generation":"41","session":"98511","window_pid":330,
            "ingress_qpc":1_003_000,"handler_qpc":1_004_000,"marker":marker,
        }))?;
        let mut data: BTreeMap<String, Vec<u8>> = BTreeMap::from([
            (ACK.into(), ack.clone()),
            (REQUEST.into(), request.clone()),
            (
                TRIGGER.into(),
                serde_json::to_vec(&json!({
                    "schema":1,"scope":scope,"generation":"41","session":"98511","window_pid":330,
                    "qpc_frequency":1_000_000,"start_qpc":1_001_000,
                }))?,
            ),
            (
                TRACE.into(),
                serde_json::to_vec(&json!({
                    "schema":1,"scope":scope,"generation":"41","session":"98511","window_pid":330,
                    "clock":"windows-qpc-dxgi-output","observer_sha256":observer,
                    "trigger_qpc":1_001_000,"qpc_frequency":1_000_000,
                    "event":{
                        "sequence":0,"action":"stop","dom_marker":marker,"displayed_marker":marker,
                        "scheduled_qpc":1_002_000,"ingress_qpc":1_003_000,"handler_qpc":1_004_000,
                        "dom_qpc":1_005_000,"displayed_qpc":1_011_000,
                    },
                }))?,
            ),
            (
                NATIVE.into(),
                serde_json::to_vec(&json!({
                    "schema":1,"scope":scope,"generation":"41","session":"98511","window_pid":330,
                    "ui_request_sha256":hex(&hash(&request)),
                    "native_stop":{
                        "generation":"41","observed":"dispatched","already_requested":false,
                        "acknowledgement_sha256":hex(&hash(&ack)),
                        "native_ingress_qpc_ns":"1006000000","ack_persisted_qpc_ns":"1009000000",
                    }
                }))?,
            ),
        ]);
        for ((name, stage), time) in MILESTONES.into_iter().zip([13u64, 16, 18, 19]) {
            data.insert(
                name.into(),
                serde_json::to_vec(&json!({
                    "schema":1,"stage":stage,"generation":"41","root_pid":331,"exit_success":false,
                    "qpc_ns":(1_000_000_000 + time * 1_000_000).to_string(),
                    "owner_generation":1_319,
                }))?,
            );
        }
        let anchor = StopAnchor {
            scope,
            generation: "41".into(),
            session: "98511".into(),
            window_pid: 330,
            observer_sha256: observer,
            config,
            consent,
            qpc_zero_ns: 1_000_000_000,
            sources: data
                .iter()
                .map(|(name, raw)| (name.clone(), hex(&hash(raw))))
                .collect(),
        };
        let ui = json!({
            "generation":"40","session":"4312","stop_probe":{
                "generation":"41","session":"98511","pid":330,
                "action":"stop","dispatched":true,"ack_generation":"41","result_commits":0,
                "render_observation":"presentation_feedback","ingress_ms":3.0,"handler_ms":4.0,
                "dom_ms":5.0,"render_ms":11.0,"ack_ms":9.0,"terminal_ms":13.0,
                "quiescent_ms":16.0,"release_ms":19.0,
            }
        });
        Ok((anchor, ui, data))
    }

    #[test]
    fn requires_original_ui_ack_terminal_and_release_with_distinct_scopes() -> io::Result<()> {
        let (mut scope, mut report, mut data) = fixture()?;
        let member = |name: &str| {
            data.get(name)
                .cloned()
                .ok_or_else(|| invalid("absent sample"))
        };
        verify(&scope, &report, member)?;
        report["stop_probe"]["release_ms"] = json!(18.0);
        assert!(verify(&scope, &report, member).is_err());
        report["stop_probe"]["release_ms"] = json!(19.0);
        let missing = |name: &str| {
            if name == ACK {
                Err(invalid("lost first ACK"))
            } else {
                member(name)
            }
        };
        assert!(verify(&scope, &report, missing).is_err());
        let changed = "owner-release.json";
        let mut release: Value = serde_json::from_slice(&data[changed])?;
        release["owner_generation"] = json!(999);
        let bytes = serde_json::to_vec(&release)?;
        scope.sources.insert(changed.into(), hex(&hash(&bytes)));
        data.insert(changed.into(), bytes);
        assert!(
            verify(&scope, &report, |name| data
                .get(name)
                .cloned()
                .ok_or_else(|| invalid("absent sample")))
            .is_err()
        );
        Ok(())
    }
}
