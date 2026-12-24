//! Replay acquisition of a native transfer owner and its durable reservation.
use crate::ownership::lab_traffic::review::coordinator::replay_reservation;
use kvalah_protocol::hash::sha256;
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;

pub(crate) const MEMBER: &str = "transfer-admission.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema: u8,
    workload: String,
    generation: String,
    owner_generation: u64,
    root_pid: u32,
    request_sha256: String,
    config: String,
    route: String,
    consent: String,
    reservation_sha256: String,
    observed_qpc_ns: String,
}

#[derive(Serialize)]
pub(super) struct Observation {
    pub(super) owner_generation: u64,
    pub(super) root_pid: u32,
    reservation_sha256: String,
    pub(super) observed_qpc_ns: String,
}

fn qpc(raw: &str) -> Option<u64> {
    raw.parse::<u64>()
        .ok()
        .filter(|value| *value > 0 && value.to_string() == raw)
}

pub(super) fn review(
    capture: &Directory,
    binding: &Value,
    request_sha256: &str,
    receipt_sha256: &str,
) -> io::Result<Observation> {
    let invalid = |reason| io::Error::new(io::ErrorKind::InvalidData, reason);
    let primary = capture
        .child("transfer-primary", false)
        .map_err(io::Error::other)?;
    let raw = primary
        .read(MEMBER, 8192)
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("anchored transfer admission is missing"))?;
    if sha256(&raw).to_string() != receipt_sha256 {
        return Err(invalid(
            "transfer admission differs from its external anchor",
        ));
    }
    let receipt: Receipt = serde_json::from_slice(&raw)?;
    if receipt.schema != 1
        || receipt.workload != "model-transfer"
        || receipt.owner_generation == 0
        || receipt.root_pid == 0
        || receipt.request_sha256 != request_sha256
        || binding["generation"] != receipt.generation
        || binding["config"] != receipt.config
        || binding["route"] != receipt.route
        || binding["consent"] != receipt.consent
    {
        return Err(invalid(
            "transfer owner belongs to a different launch or consent",
        ));
    }
    let reservation = primary
        .read("quota-reserved.json", 512 * 1024)
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("transfer admission has no durable quota reservation"))?;
    if sha256(&reservation).to_string() != receipt.reservation_sha256 {
        return Err(invalid(
            "transfer admission refers to another quota reservation",
        ));
    }
    replay_reservation(&reservation)?;
    let reservation: Value = serde_json::from_slice(&reservation)?;
    let observed = qpc(&receipt.observed_qpc_ns);
    let reserved = reservation["reserved_observed_qpc_ns"]
        .as_str()
        .and_then(qpc);
    if reservation["schema"] != 2
        || reservation["role"] != "msi"
        || reservation["generation"] != receipt.generation
        || reservation["desktop_sha256"] != binding["desktop"]
        || reservation["route"] != receipt.route
        || reservation["write"]["pid"] != receipt.root_pid
        || reserved
            .zip(observed)
            .is_none_or(|(reserved, observed)| reserved > observed)
    {
        return Err(invalid(
            "transfer admission and quota reservation disagree about the owner or time",
        ));
    }
    Ok(Observation {
        owner_generation: receipt.owner_generation,
        root_pid: receipt.root_pid,
        reservation_sha256: receipt.reservation_sha256,
        observed_qpc_ns: receipt.observed_qpc_ns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn transfer_admission_requires_the_same_request_and_replayed_reservation() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let capture = Directory::open(root.path()).map_err(io::Error::other)?;
        capture
            .create_directory("transfer-primary")
            .map_err(io::Error::other)?;
        let records = capture
            .child("transfer-primary", false)
            .map_err(io::Error::other)?;
        let binding = json!({
            "generation":"3", "desktop":"a".repeat(64), "route":"b".repeat(64),
            "config":"c".repeat(64), "consent":"d".repeat(64),
        });
        let request = "e".repeat(64);
        let mut reserve = json!({
            "schema":2, "role":"msi", "generation":"3", "desktop_sha256":binding["desktop"],
            "route":binding["route"], "available":120, "reserved_observed_qpc_ns":"200",
            "requests":[["short/3/rog",60],["short/3/mac",60]],
            "write":{"day":7,"pid":19,"durable_elapsed_ns":0,"before":null,
                "after":r#"{"day":7,"operations":{"short/3/mac":{"reserved":60,"settled":null},"short/3/rog":{"reserved":60,"settled":null}}}"#},
        });
        let original = serde_json::to_vec(&reserve)?;
        records
            .create("quota-reserved.json", &original)
            .map_err(io::Error::other)?;
        let mut candidate = json!({
            "schema":1,"workload":"model-transfer","generation":"3","owner_generation":11,
            "root_pid":19,"request_sha256":request,"config":binding["config"],
            "route":binding["route"],"consent":binding["consent"],
            "reservation_sha256":sha256(&original).to_string(),"observed_qpc_ns":"205",
        });
        let check = |event: &Value| {
            let bytes = serde_json::to_vec(event)?;
            records.replace(MEMBER, &bytes).map_err(io::Error::other)?;
            review(&capture, &binding, &request, &sha256(&bytes).to_string())
        };
        let admitted = check(&candidate)?;
        assert_eq!(admitted.owner_generation, 11);
        assert_eq!(admitted.observed_qpc_ns, "205");

        for (field, value) in [
            ("observed_qpc_ns", json!("199")),
            ("request_sha256", json!("f".repeat(64))),
            ("root_pid", json!(20)),
            ("consent", json!("f".repeat(64))),
        ] {
            let mut changed = candidate.clone();
            changed[field] = value;
            assert!(check(&changed).is_err(), "{field}");
        }
        reserve["write"]["after"] = json!(r#"{"day":7,"operations":{}}"#);
        let changed_reservation = serde_json::to_vec(&reserve)?;
        records
            .replace("quota-reserved.json", &changed_reservation)
            .map_err(io::Error::other)?;
        candidate["reservation_sha256"] = json!(sha256(&changed_reservation).to_string());
        assert!(check(&candidate).is_err());
        Ok(())
    }
}
