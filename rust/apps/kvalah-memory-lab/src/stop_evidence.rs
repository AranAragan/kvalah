//! Original Stop acknowledgement records from the protected Desktop command.
use crate::{campaign_evidence::STOP_PHASES, hash, hex, parse_id, short_pages::Role};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, io};

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AckAnchor {
    pub phase: String,
    pub generation: String,
    pub config: String,
    pub consent: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receiver: Option<ReceiverAnchor>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReceiverAnchor {
    pub provider: Role,
    pub run: String,
    pub pid: u32,
    pub request_sha256: String,
    pub supervisor_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ack {
    schema: u8,
    generation: String,
    config: String,
    consent: String,
    clock: String,
    ingress_ms: u64,
    ack_ms: u64,
    phase_observed: String,
    revocation_persisted: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AckClock {
    pub schema: u8,
    pub clock: String,
    pub generation: String,
    pub config: String,
    pub consent: String,
    pub ack_sha256: String,
    pub ingress_qpc_ns: String,
    pub persisted_qpc_ns: String,
}

pub const ACK_CLOCK: &str = "windows-qpc-ns";

#[derive(Serialize)]
pub struct ReviewedAck {
    pub phase: String,
    pub generation: String,
    pub sha256: String,
    pub ingress_ms: u64,
    pub ack_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock: Option<AckClock>,
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn expected_ack_phase(phase: &str) -> Option<&'static str> {
    match phase {
        "before-owner" => Some("before-dispatch"),
        "before-first-byte" | "partial-frame" => Some("page-preparation"),
        "isolated-loading" | "executing" => Some("dispatched"),
        _ => None,
    }
}

impl AckClock {
    pub fn check(
        &self,
        generation: &str,
        config: &str,
        consent: &str,
        ack: &str,
    ) -> io::Result<()> {
        let qpc = |raw: &str| {
            raw.parse::<u64>()
                .ok()
                .filter(|value| *value > 0 && value.to_string() == raw)
        };
        if self.schema != 1
            || self.clock != ACK_CLOCK
            || self.generation != generation
            || self.config != config
            || self.consent != consent
            || self.ack_sha256 != ack
            || qpc(&self.ingress_qpc_ns)
                .zip(qpc(&self.persisted_qpc_ns))
                .is_none_or(|(ingress, persisted)| ingress > persisted)
        {
            return Err(invalid(
                "Stop QPC record differs from the original persisted ACK",
            ));
        }
        Ok(())
    }
}

/// Replay the original persisted acknowledgement for one protected consent.
pub fn verify_acknowledgement(
    anchor: &AckAnchor,
    mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> io::Result<ReviewedAck> {
    let phase = anchor.phase.as_str();
    let expected_phase = expected_ack_phase(phase)
        .ok_or_else(|| invalid(format!("unknown Stop acknowledgement phase {phase}")))?;
    if !anchor
        .generation
        .parse::<u64>()
        .is_ok_and(|value| value != 0 && value.to_string() == anchor.generation)
        || [&anchor.config, &anchor.consent, &anchor.sha256]
            .into_iter()
            .any(|digest| !parse_id(digest).is_ok_and(|id| hex(&id) == *digest))
    {
        return Err(invalid(format!("invalid Stop ACK scope for {phase}")));
    }
    let member = format!("mt01-stop-ack-{}.json", anchor.generation);
    let raw = read(&member)?;
    if hex(&hash(&raw)) != anchor.sha256 {
        return Err(invalid(format!("original Stop ACK changed for {phase}")));
    }
    let ack: Ack = serde_json::from_slice(&raw)?;
    if ack.schema != 1
        || ack.generation != anchor.generation
        || ack.config != anchor.config
        || ack.consent != anchor.consent
        || ack.clock != "windows-kernel-uptime-ms"
        || !ack.revocation_persisted
        || !matches!(
            ack.phase_observed.as_str(),
            "before-dispatch" | "page-preparation" | "dispatched"
        )
        || (anchor.clock_sha256.is_some() && ack.phase_observed != expected_phase)
        || ack.ingress_ms > ack.ack_ms
    {
        return Err(invalid(format!(
            "original Stop ACK disagrees with its scope for {phase}"
        )));
    }
    let clock = if let Some(expected) = &anchor.clock_sha256 {
        let member = format!("mt01-stop-clock-{}.json", anchor.generation);
        let raw = read(&member)?;
        if hex(&hash(&raw)) != *expected {
            return Err(invalid(format!(
                "primary Stop QPC record changed for {phase}"
            )));
        }
        let clock: AckClock = serde_json::from_slice(&raw)?;
        clock.check(
            &anchor.generation,
            &anchor.config,
            &anchor.consent,
            &anchor.sha256,
        )?;
        Some(clock)
    } else {
        None
    };
    Ok(ReviewedAck {
        phase: anchor.phase.clone(),
        generation: anchor.generation.clone(),
        sha256: anchor.sha256.clone(),
        ingress_ms: ack.ingress_ms,
        ack_ms: ack.ack_ms,
        clock,
    })
}

/// Binds each summary row to the first persisted ACK for its own consent.
/// Establishing the trigger, terminal outcome and release requires other evidence.
pub fn verify(
    document: &Value,
    anchors: &[AckAnchor],
    mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> io::Result<Vec<ReviewedAck>> {
    let attempts = document["attempts"]
        .as_array()
        .filter(|attempts| attempts.len() == STOP_PHASES.len())
        .ok_or_else(|| invalid("Stop requires one attempt per registered phase"))?;
    let expected_phases = BTreeSet::from(STOP_PHASES);
    let phases: BTreeSet<_> = anchors.iter().map(|entry| entry.phase.as_str()).collect();
    let generations: BTreeSet<_> = anchors.iter().map(|entry| &entry.generation).collect();
    if anchors.len() != STOP_PHASES.len()
        || phases != expected_phases
        || generations.len() != STOP_PHASES.len()
    {
        return Err(invalid(
            "Stop ACK anchors need five phases on distinct generations",
        ));
    }
    STOP_PHASES
        .into_iter()
        .map(|phase| {
            let anchor = anchors
                .iter()
                .find(|entry| entry.phase == phase)
                .ok_or_else(|| invalid("missing Stop ACK anchor"))?;
            let mut matches = attempts.iter().filter(|row| row["phase"] == phase);
            let attempt = matches
                .next()
                .ok_or_else(|| invalid(format!("missing Stop phase {phase}")))?;
            if matches.next().is_some() || attempt["generation"] != anchor.generation {
                return Err(invalid(format!("ambiguous Stop generation for {phase}")));
            }
            let ack = verify_acknowledgement(anchor, &mut read)?;
            if attempt["stop_ms"] != ack.ingress_ms || attempt["ack_ms"] != ack.ack_ms {
                return Err(invalid(format!(
                    "Stop ACK disagrees with the first observed request for {phase}"
                )));
            }
            Ok(ack)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn each_stop_requires_the_original_ack_for_its_generation() -> io::Result<()> {
        let mut attempts = Vec::new();
        let mut anchors = Vec::new();
        let mut receipts = BTreeMap::new();
        for (index, phase) in STOP_PHASES.into_iter().enumerate() {
            let generation = (index + 1).to_string();
            let stop = 7 * index as u64 + 1;
            let ack = stop + 1;
            let config = "1".repeat(64);
            let consent = format!("{:064x}", index + 1);
            let bytes = serde_json::to_vec(&json!({
                "schema":1,"generation":generation,"config":config,"consent":consent,
                "clock":"windows-kernel-uptime-ms","ingress_ms":stop,"ack_ms":ack,
                "phase_observed":expected_ack_phase(phase),"revocation_persisted":true
            }))?;
            anchors.push(AckAnchor {
                phase: phase.into(),
                generation: generation.clone(),
                config,
                consent,
                sha256: hex(&hash(&bytes)),
                clock_sha256: None,
                receiver: None,
            });
            receipts.insert(format!("mt01-stop-ack-{generation}.json"), bytes);
            attempts
                .push(json!({"phase":phase,"generation":generation,"stop_ms":stop,"ack_ms":ack}));
        }
        let document = json!({"attempts":attempts});
        let read = |name: &str| {
            receipts
                .get(name)
                .cloned()
                .ok_or_else(|| invalid("missing test receipt"))
        };
        assert_eq!(verify(&document, &anchors, read)?.len(), STOP_PHASES.len());
        assert!(verify(&document, &anchors[..4], read).is_err());
        assert!(verify(&document, &anchors, |_| Err(invalid("lost ACK"))).is_err());
        assert!(verify(&document, &anchors, |_| read("mt01-stop-ack-1.json")).is_err());
        let mut changed = document.clone();
        changed["attempts"][0]["ack_ms"] = json!(33);
        assert!(verify(&changed, &anchors, read).is_err());

        let mut raw: Value = serde_json::from_slice(&read("mt01-stop-ack-1.json")?)?;
        raw["phase_observed"] = json!("terminal");
        let raw = serde_json::to_vec(&raw)?;
        anchors[0].sha256 = hex(&hash(&raw));
        assert!(
            verify(&document, &anchors, |name| {
                if name == "mt01-stop-ack-1.json" {
                    Ok(raw.clone())
                } else {
                    read(name)
                }
            })
            .is_err()
        );
        anchors[0].sha256 = hex(&hash(&receipts["mt01-stop-ack-1.json"]));
        for anchor in &mut anchors {
            let clock = AckClock {
                schema: 1,
                clock: ACK_CLOCK.into(),
                generation: anchor.generation.clone(),
                config: anchor.config.clone(),
                consent: anchor.consent.clone(),
                ack_sha256: anchor.sha256.clone(),
                ingress_qpc_ns: "100".into(),
                persisted_qpc_ns: "200".into(),
            };
            let raw = serde_json::to_vec(&clock)?;
            anchor.clock_sha256 = Some(hex(&hash(&raw)));
            receipts.insert(format!("mt01-stop-clock-{}.json", anchor.generation), raw);
        }
        let read = |name: &str| {
            receipts
                .get(name)
                .cloned()
                .ok_or_else(|| invalid("missing test receipt"))
        };
        let verified = verify(&document, &anchors, read)?;
        assert_eq!(
            verified.iter().filter(|row| row.clock.is_some()).count(),
            STOP_PHASES.len()
        );
        assert!(
            verify(&document, &anchors, |name| {
                if name == "mt01-stop-clock-1.json" {
                    return Err(invalid("first QPC record lost"));
                }
                read(name)
            })
            .is_err()
        );
        let name = "mt01-stop-clock-1.json";
        let good: Value = serde_json::from_slice(&read(name)?)?;
        for (field, substitute) in [
            ("ack_sha256", json!("f".repeat(64))),
            ("generation", json!("2")),
            ("persisted_qpc_ns", json!("99")),
            ("ingress_qpc_ns", json!("0100")),
        ] {
            let mut changed = good.clone();
            changed[field] = substitute;
            let raw = serde_json::to_vec(&changed)?;
            anchors[0].clock_sha256 = Some(hex(&hash(&raw)));
            assert!(
                verify(&document, &anchors, |member| {
                    if member == name {
                        Ok(raw.clone())
                    } else {
                        read(member)
                    }
                })
                .is_err(),
                "{field}"
            );
        }
        Ok(())
    }
}
