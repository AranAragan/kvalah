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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cuda: Option<CudaPhaseAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_wait: Option<OwnerWaitAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readmission_sha256: Option<String>,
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

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CudaPhaseAnchor {
    pub request_sha256: String,
    pub supervisor_sha256: String,
    pub pid: u32,
    pub launcher: crate::cuda_evidence::LauncherBinding,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OwnerWaitAnchor {
    pub request_sha256: String,
    pub supervisor_sha256: String,
    pub terminal_sha256: String,
    pub quiescent_sha256: String,
    pub pid: u32,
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
pub const CUDA_STOP_STAGES: [&str; 4] = [
    "loading-observed",
    "loading-finished",
    "computing-observed",
    "computing-finished",
];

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

fn qpc(raw: &str) -> Option<u64> {
    raw.parse::<u64>()
        .ok()
        .filter(|value| *value > 0 && value.to_string() == raw)
}

impl AckClock {
    pub fn check(
        &self,
        generation: &str,
        config: &str,
        consent: &str,
        ack: &str,
    ) -> io::Result<()> {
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

#[derive(Debug, PartialEq, Eq)]
pub struct CudaTrigger {
    pub phase_ms: u64,
    pub end_witness_ms: u64,
}

/// Qualify a Stop only when it is bracketed by the actual isolated worker's
/// entry and completion observations on one Windows QPC timeline.
pub fn verify_cuda_phase(
    diagnostics: &[u8],
    anchor: &CudaPhaseAnchor,
    ack: &ReviewedAck,
) -> io::Result<CudaTrigger> {
    let (start, end) = match ack.phase.as_str() {
        "isolated-loading" => (0, 1),
        "executing" => (2, 3),
        _ => return Err(invalid("CUDA requires a loading or executing Stop")),
    };
    let ingress = ack
        .clock
        .as_ref()
        .and_then(|clock| qpc(&clock.ingress_qpc_ns))
        .ok_or_else(|| invalid("CUDA Stop requires the original ingress QPC"))?;
    let qpc_time = |value: &Value, field: &str| value[field].as_str().and_then(qpc);
    let launcher = &anchor.launcher;
    if [
        &anchor.request_sha256,
        &anchor.supervisor_sha256,
        &launcher.binary_sha256,
        &launcher.sid_sha256,
    ]
    .into_iter()
    .any(|value| !parse_id(value).is_ok_and(|id| hex(&id) == *value))
    {
        return Err(invalid("CUDA Stop anchors are malformed"));
    }
    let mut observed = None;
    let mut phases = Vec::new();
    for line in diagnostics.split_inclusive(|&byte| byte == b'\n') {
        let job = line.starts_with(b"{\"short_cuda_job\":");
        if !job && !line.starts_with(b"{\"short_cuda_phase\":") {
            continue;
        }
        if !line.ends_with(b"\n") {
            return Err(invalid("truncated CUDA Stop observation"));
        }
        let event = crate::pilot_score::parse_unique_json(line)?;
        if event["pid"] != anchor.pid || event["parent"] != launcher.parent_pid {
            return Err(invalid("CUDA Stop process or supervisor differs"));
        }
        if job {
            if observed.is_some()
                || anchor.pid == 0
                || launcher.parent_pid == 0
                || anchor.pid == launcher.parent_pid
                || !(1..=25).contains(&launcher.cpu_pct)
                || event["short_cuda_job"] != true
                || event["appcontainer"] != true
                || event["binary_sha256"] != launcher.binary_sha256
                || event["appcontainer_sid_sha256"] != launcher.sid_sha256
                || event["cpu_pct"] != launcher.cpu_pct
                || event["job_members"] != 1
                || event["job_member_limit"] != 1
                || event["capabilities"] != 0
                || event["handles"] != 0
                || event["child_process_policy"] != "restricted"
                || event["clock"] != "windows-query-performance-counter"
            {
                return Err(invalid(
                    "CUDA Stop requires one matching isolated Job launch",
                ));
            }
            observed = Some(
                qpc_time(&event, "observed_ns")
                    .ok_or_else(|| invalid("CUDA Stop launch clock missing"))?,
            );
            continue;
        }
        let previous = observed.ok_or_else(|| invalid("CUDA Stop phase predates its Job"))?;
        let ordinal = phases.len();
        let phase = CUDA_STOP_STAGES
            .get(ordinal)
            .ok_or_else(|| invalid("extra CUDA Stop phase"))?;
        let (worker, seen) = qpc_time(&event, "worker_qpc_ns")
            .zip(qpc_time(&event, "observed_qpc_ns"))
            .filter(|(worker, seen)| previous <= *worker && worker <= seen)
            .ok_or_else(|| invalid("CUDA Stop phase has an invalid QPC order"))?;
        let boot = event["boot_ms"]
            .as_u64()
            .ok_or_else(|| invalid("CUDA Stop supervisor clock missing"))?;
        if event["short_cuda_phase"] != true
            || event["generation"] != ack.generation
            || event["stage"] != *phase
            || event["ordinal"] != ordinal / 2
            || phases
                .last()
                .is_some_and(|&(_, earlier_seen, earlier_boot)| {
                    seen < earlier_seen || boot < earlier_boot
                })
        {
            return Err(invalid(
                "CUDA Stop phases have stale scope or unexpected order",
            ));
        }
        observed = Some(worker);
        phases.push((worker, seen, boot));
    }
    let (entry, finish) = phases
        .get(start)
        .zip(phases.get(end))
        .ok_or_else(|| invalid("CUDA Stop phase has no measured entry and end"))?;
    if !(entry.1 < ingress
        && ingress < finish.0
        && entry.2 <= ack.ingress_ms
        && ack.ingress_ms <= finish.2)
    {
        return Err(invalid("Stop ingress was outside the observed CUDA phase"));
    }
    Ok(CudaTrigger {
        phase_ms: entry.2,
        end_witness_ms: finish.2,
    })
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
    fn cuda_stop_requires_an_observed_entry_and_a_worker_end_after_ingress() -> io::Result<()> {
        let anchor = CudaPhaseAnchor {
            request_sha256: "1".repeat(64),
            supervisor_sha256: "2".repeat(64),
            pid: 19,
            launcher: crate::cuda_evidence::LauncherBinding {
                parent_pid: 18,
                binary_sha256: "3".repeat(64),
                sid_sha256: "4".repeat(64),
                cpu_pct: 15,
            },
        };
        let line =
            |kind: &str, body: Value| format!("{{\"{kind}\":true,{}\n", &body.to_string()[1..]);
        let launch = line(
            "short_cuda_job",
            json!({
                "pid":19,"parent":18,"appcontainer":true,
                "binary_sha256":anchor.launcher.binary_sha256,"appcontainer_sid_sha256":anchor.launcher.sid_sha256,
                "cpu_pct":15,"job_members":1,"job_member_limit":1,"capabilities":0,"handles":0,
                "child_process_policy":"restricted","clock":"windows-query-performance-counter","observed_ns":"100",
            }),
        );
        let mut marks: Vec<_> = CUDA_STOP_STAGES.into_iter().enumerate().map(|(index, stage)| {
            let time = 150 + index * 50;
            json!({"stage":stage,"ordinal":index / 2,"pid":19,"parent":18,"generation":"3",
                "worker_qpc_ns":time.to_string(),"observed_qpc_ns":(time+5).to_string(),"boot_ms":50+index*5})
        }).collect();
        let review = |marks: &[Value], ack: &ReviewedAck| {
            let mut diagnostics = launch.clone();
            for row in marks {
                diagnostics.push_str(&line("short_cuda_phase", row.clone()));
            }
            verify_cuda_phase(diagnostics.as_bytes(), &anchor, ack)
        };
        let mut ack = ReviewedAck {
            phase: "isolated-loading".into(),
            generation: "3".into(),
            sha256: "5".repeat(64),
            ingress_ms: 54,
            ack_ms: 55,
            clock: Some(AckClock {
                schema: 1,
                clock: ACK_CLOCK.into(),
                generation: "3".into(),
                config: "6".repeat(64),
                consent: "7".repeat(64),
                ack_sha256: "5".repeat(64),
                ingress_qpc_ns: "175".into(),
                persisted_qpc_ns: "178".into(),
            }),
        };
        assert_eq!(
            review(&marks[..2], &ack)?,
            CudaTrigger {
                phase_ms: 50,
                end_witness_ms: 55
            }
        );
        assert!(review(&marks[..1], &ack).is_err());
        ack.phase = "executing".into();
        assert!(review(&marks, &ack).is_err());
        let clock = ack.clock.as_mut().unwrap();
        clock.ingress_qpc_ns = "275".into();
        clock.persisted_qpc_ns = "279".into();
        ack.ingress_ms = 64;
        ack.ack_ms = 65;
        assert_eq!(
            review(&marks, &ack)?,
            CudaTrigger {
                phase_ms: 60,
                end_witness_ms: 65
            }
        );
        assert!(review(&marks[..3], &ack).is_err());
        marks[2]["generation"] = json!("4");
        assert!(review(&marks, &ack).is_err());
        Ok(())
    }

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
                cuda: None,
                owner_wait: None,
                readmission_sha256: None,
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
