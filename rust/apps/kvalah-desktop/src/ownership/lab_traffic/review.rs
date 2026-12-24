//! Offline reconciliation of the provider's atomic ledger writes and signed wire binding.
use super::{Directory, LIMIT, Ledger, LedgerWrite};
use crate::memory_evidence::read_member;
use kvalah_memory_lab::{
    QuotaAnchors, android_wire, campaign_evidence, host_quota, planned_wire_window,
    short_pages::Role, traffic_evidence, verify_android_quota,
};
use kvalah_protocol::hash::sha256;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, ffi::OsString, io, path::Path};

pub(crate) mod coordinator;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignPrimary {
    calibration_anchors_sha256: String,
    coordinator: coordinator::Pins,
    providers: BTreeMap<Role, Anchors>,
    s21_outcome_sha256: String,
}

const RECORD_LIMIT: u64 = 512 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Anchors {
    commit: String,
    tree: String,
    scope: Scope,
    reserved_bytes: u64,
    policy_limit_bytes: u64,
    transcript_sha256: Option<String>,
    #[serde(default)]
    preflight_sha256: Option<String>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Scope {
    role: Role,
    run: String,
    generation: String,
    grant: String,
    profile_sha256: String,
    desktop_sha256: String,
    peer: String,
    local_identity: String,
    consent: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reservation {
    schema: u8,
    scope: Scope,
    operation: String,
    available: u64,
    reserved: u64,
    write: LedgerWrite,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settlement {
    schema: u8,
    scope: Scope,
    operation: String,
    reserved: u64,
    received: u64,
    sent: u64,
    storage_ok: bool,
    write: LedgerWrite,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preflight {
    fragment_source_ready: bool,
    wire_window: u64,
    generation: String,
    quota: Policy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    policy_limit_bytes: u64,
    grant: String,
    profile_sha256: String,
}

#[derive(Serialize)]
struct Report<'a> {
    commit: &'a str,
    tree: &'a str,
    role: Role,
    generation: &'a str,
    run: &'a str,
    reservation_local_day: u32,
    settlement_local_day: u32,
    reserved_bytes: u64,
    charged_bytes: u64,
    refunded_bytes: u64,
    provider_tls_rx: u64,
    provider_tls_tx: u64,
    receiver: Option<traffic_evidence::Direction>,
    storage_terminal: bool,
    signed_witness_verified: bool,
    transcript_binding_verified: bool,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn raw_book(raw: Option<&str>) -> io::Result<Ledger> {
    let Some(raw) = raw else {
        return Ok(Ledger::default());
    };
    if raw.len() > LIMIT {
        return Err(invalid("primary host ledger exceeds its limit"));
    }
    let decoded: Ledger = serde_json::from_str(raw)?;
    // The protected writer persists this exact representation. This also rejects duplicate keys.
    if serde_json::to_string(&decoded)? != raw {
        return Err(invalid(
            "primary host ledger bytes differ from the writer format",
        ));
    }
    decoded.charged()?;
    Ok(decoded)
}

fn replay_write(
    write: &LedgerWrite,
    apply: impl FnOnce(&mut Ledger) -> io::Result<()>,
) -> io::Result<()> {
    let mut before = raw_book(write.before.as_deref())?;
    before.roll(write.day)?;
    apply(&mut before)?;
    if serde_json::to_string(&before)? != write.after {
        return Err(invalid(
            "replayed host quota differs from the committed ledger",
        ));
    }
    Ok(())
}

fn replay_pair(reserve: &Reservation, settled: &Settlement, expected: &Anchors) -> io::Result<u64> {
    let scope = &expected.scope;
    let generation = scope.generation.parse::<u64>().map_err(io::Error::other)?;
    let operation = format!("cache/{generation:016x}");
    if reserve.schema != 1
        || settled.schema != 1
        || !hex(&expected.commit, 40)
        || !hex(&expected.tree, 40)
        || !matches!(scope.role, Role::Rog | Role::Mac)
        || generation == 0
        || generation.to_string() != scope.generation
        || !hex(&scope.run, 16)
        || [
            &scope.grant,
            &scope.profile_sha256,
            &scope.desktop_sha256,
            &scope.peer,
            &scope.local_identity,
            &scope.consent,
        ]
        .iter()
        .any(|field| !hex(field, 64))
        || reserve.scope != *scope
        || settled.scope != *scope
        || reserve.operation != operation
        || settled.operation != operation
        || reserve.reserved != expected.reserved_bytes
        || settled.reserved != reserve.reserved
        || reserve.available > expected.policy_limit_bytes
        || reserve.available < reserve.reserved
        || reserve.write.day == 0
        || reserve.write.day > settled.write.day
        || reserve.write.pid == 0
        || reserve.write.pid != settled.write.pid
        || reserve.write.durable_elapsed_ns > settled.write.durable_elapsed_ns
    {
        return Err(invalid(
            "provider quota source, limit or transaction order differs",
        ));
    }
    replay_write(&reserve.write, |ledger| {
        ledger.reserve_exact(reserve.available, &[(&reserve.operation, reserve.reserved)])
    })?;
    let actual = settled
        .received
        .checked_add(settled.sent)
        .ok_or_else(|| invalid("provider wire total overflows"))?;
    replay_write(&settled.write, |ledger| {
        if !ledger
            .operations
            .get(&operation)
            .is_some_and(|hold| hold.reserved == reserve.reserved && hold.settled.is_none())
        {
            return Err(invalid(
                "provider settlement lacks the original open reservation",
            ));
        }
        ledger.finish(&operation, Some(actual))
    })?;
    Ok(actual)
}

fn member(dir: &Directory, name: &str, limit: u64) -> io::Result<Vec<u8>> {
    dir.read(name, limit)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("primary quota evidence missing ({name})"),
            )
        })
}

fn policy(provider: &Directory, scope: &Scope, reserved: u64) -> io::Result<(Preflight, String)> {
    let raw = member(provider, "mt013-quota-preflight.json", 8192)?;
    let check: Preflight = serde_json::from_slice(&raw)?;
    if !check.fragment_source_ready
        || check.wire_window != reserved
        || check.generation != scope.generation
        || check.quota.grant != scope.grant
        || check.quota.profile_sha256 != scope.profile_sha256
        || check.quota.policy_limit_bytes < reserved
    {
        return Err(invalid(
            "quota preflight differs from the original provider and read grant",
        ));
    }
    Ok((check, sha256(&raw).to_string()))
}

fn review<'a>(
    provider: &Directory,
    transport: Option<&Directory>,
    pins: &'a Anchors,
) -> io::Result<Report<'a>> {
    let reserved = member(provider, "mt013-quota-reserved.json", RECORD_LIMIT)?;
    let settled = member(provider, "mt013-quota-settled.json", RECORD_LIMIT)?;
    let seal = member(provider, "mt013-quota-witness.json", 8192)?;
    let attestation = host_quota::verify(&seal, &pins.scope.local_identity)?;
    if attestation.reservation_sha256 != sha256(&reserved).to_string()
        || attestation.settlement_sha256 != sha256(&settled).to_string()
    {
        return Err(invalid(
            "provider signature does not bind both quota ledgers",
        ));
    }
    let reserved: Reservation = serde_json::from_slice(&reserved)?;
    let settled: Settlement = serde_json::from_slice(&settled)?;
    let spent = replay_pair(&reserved, &settled, pins)?;
    if settled.storage_ok && attestation.exporter_binding.is_none() {
        return Err(invalid(
            "provider terminal is missing its authenticated TLS binding",
        ));
    }
    let receiver = match (transport, &pins.transcript_sha256) {
        (None, None) => None,
        (Some(transport), Some(pin)) => {
            let role = pins.scope.role.name();
            let raw = member(transport, &format!("{role}.ndjson"), 8 * 1024 * 1024)?;
            if sha256(&raw).to_string() != *pin {
                return Err(invalid(
                    "provider transcript differs from the external digest",
                ));
            }
            let bodies = transport.child(role, false).map_err(io::Error::other)?;
            let trace =
                traffic_evidence::verify_transcript(&raw, &pins.scope.local_identity, |id| {
                    member(&bodies, id, 3072)
                })?;
            let direction = trace.direction();
            let count = u32::try_from(direction.reads + 1).map_err(io::Error::other)?;
            if attestation.exporter_binding.as_deref() != Some(trace.exporter_binding())
                || planned_wire_window(count)? != reserved.reserved
                || !settled.storage_ok
            {
                return Err(invalid(
                    "provider quota and signed G/X refer to different or incomplete transfers",
                ));
            }
            Some(direction)
        }
        _ => {
            return Err(invalid(
                "both the transcript and its external digest are required",
            ));
        }
    };
    Ok(Report {
        commit: &pins.commit,
        tree: &pins.tree,
        role: pins.scope.role,
        generation: &pins.scope.generation,
        run: &pins.scope.run,
        reservation_local_day: reserved.write.day,
        settlement_local_day: settled.write.day,
        reserved_bytes: reserved.reserved,
        charged_bytes: spent,
        refunded_bytes: reserved.reserved - spent,
        provider_tls_rx: settled.received,
        provider_tls_tx: settled.sent,
        transcript_binding_verified: receiver.is_some(),
        receiver,
        storage_terminal: settled.storage_ok,
        signed_witness_verified: true,
    })
}

/// All four original ledgers use the same already reviewed short transfer.
pub(crate) fn primary(
    evidence: &Directory,
    documents: &BTreeMap<String, Vec<u8>>,
    anchors: &campaign_evidence::Anchors,
    transcripts: &BTreeMap<Role, traffic_evidence::Transcript>,
) -> io::Result<()> {
    let quota: Value = serde_json::from_slice(
        documents
            .get("quota")
            .ok_or_else(|| invalid("quota document is missing"))?,
    )?;
    let sources: CampaignPrimary = serde_json::from_value(quota["primary"].clone())
        .map_err(|_| invalid("quota document lacks the primary ledger and calibration pins"))?;
    let isolation = anchors.isolation_probe.as_ref().ok_or_else(|| {
        invalid("quota requires the same independently pinned receiver grants as isolation")
    })?;
    let hardware = evidence
        .child("quota-primary", false)
        .map_err(io::Error::other)?;
    let calibration = hardware
        .child("calibration", false)
        .map_err(io::Error::other)?;
    super::calibration::review_campaign(
        &calibration,
        &sources.calibration_anchors_sha256,
        &anchors.scope,
        &quota["samples"],
    )?;
    if !sources.providers.keys().copied().eq([Role::Rog, Role::Mac]) {
        return Err(invalid("both desktop quota providers are required"));
    }
    let msi = hardware.child("msi", false).map_err(io::Error::other)?;
    coordinator::verify(&msi, &sources.coordinator, anchors, transcripts)?;
    for (role, expected) in &sources.providers {
        let receiver = &isolation.receivers[role];
        if expected.commit != anchors.scope.commit
            || expected.tree != anchors.scope.tree
            || expected.scope.role != *role
            || expected.scope.run != receiver.grant.run()
            || expected.scope.grant != receiver.grant.subject()?
            || expected.scope.peer != receiver.receiver_cert_sha256
            || expected.scope.local_identity != receiver.provider_cert_sha256
            || anchors.peer_binaries.get(role.name()) != Some(&expected.scope.desktop_sha256)
        {
            return Err(invalid(
                "provider quota scope differs from the enrolled candidate and read grant",
            ));
        }
        let profile = hardware
            .child(role.name(), false)
            .map_err(io::Error::other)?;
        let (preflight, pin) = policy(&profile, &expected.scope, expected.reserved_bytes)?;
        if expected.preflight_sha256.as_deref() != Some(&pin)
            || expected.policy_limit_bytes != preflight.quota.policy_limit_bytes
        {
            return Err(invalid(
                "provider quota limit differs from the pinned preflight",
            ));
        }
        if !review(&profile, Some(evidence), expected)?.transcript_binding_verified {
            return Err(invalid("provider quota lacks a signed G/X binding"));
        }
    }
    let phone = &isolation.receivers[&Role::S21];
    let trace = &transcripts[&Role::S21];
    let plan_len = u32::try_from(phone.grant.reads().len() + 1).map_err(io::Error::other)?;
    let wire = android_wire::Expected {
        run: phone.grant.run().into(),
        pin: phone.provider_cert_sha256.clone(),
        subject: phone.grant.subject()?,
        reservation: planned_wire_window(plan_len)?,
        exporter_binding: Some(trace.exporter_binding().into()),
    };
    let raw = member(&hardware, "s21-outcome.json", 8192)?;
    let report = verify_android_quota(
        &raw,
        &QuotaAnchors {
            outcome_sha256: sources.s21_outcome_sha256,
            qa: false,
            wire: Some(wire),
        },
    )?;
    if report
        .transport
        .is_none_or(|proof| !proof.authenticated || !proof.row.ok)
    {
        return Err(invalid(
            "S21 quota has no matching successful signed transport receipt",
        ));
    }
    Ok(())
}

pub(crate) fn collect_primary(
    evidence: &Directory,
    anchors: &campaign_evidence::Anchors,
    transcripts: &BTreeMap<Role, traffic_evidence::Transcript>,
) -> io::Result<Vec<u8>> {
    let prior = evidence
        .read("quota.json", RECORD_LIMIT)
        .map_err(io::Error::other)?;
    let hardware = evidence
        .child("quota-primary", false)
        .map_err(io::Error::other)?;
    let msi = hardware.child("msi", false).map_err(io::Error::other)?;
    let coordinator = coordinator::collect_pins(&msi)?;
    let providers = [Role::Rog, Role::Mac]
        .into_iter()
        .map(|role| {
            let provider = hardware
                .child(role.name(), false)
                .map_err(io::Error::other)?;
            let held: Reservation = serde_json::from_slice(&member(
                &provider,
                "mt013-quota-reserved.json",
                RECORD_LIMIT,
            )?)?;
            let (preflight, pin) = policy(&provider, &held.scope, held.reserved)?;
            let transcript = member(
                evidence,
                &format!("{}.ndjson", role.name()),
                8 * 1024 * 1024,
            )?;
            Ok((
                role,
                Anchors {
                    commit: anchors.scope.commit.clone(),
                    tree: anchors.scope.tree.clone(),
                    scope: held.scope,
                    reserved_bytes: held.reserved,
                    policy_limit_bytes: preflight.quota.policy_limit_bytes,
                    transcript_sha256: Some(sha256(&transcript).to_string()),
                    preflight_sha256: Some(pin),
                },
            ))
        })
        .collect::<io::Result<_>>()?;
    let s21_outcome_sha256 = sha256(&member(&hardware, "s21-outcome.json", 8192)?).to_string();
    let calibration = hardware
        .child("calibration", false)
        .map_err(io::Error::other)?;
    let (calibration_anchors_sha256, samples) =
        super::calibration::collect_campaign(&calibration, &anchors.scope)?;
    let raw = serde_json::to_vec_pretty(&serde_json::json!({
        "scope":anchors.scope,"samples":samples,"primary":CampaignPrimary {
            calibration_anchors_sha256, coordinator, providers, s21_outcome_sha256,
        }
    }))?;
    let documents = BTreeMap::from([("quota".into(), raw.clone())]);
    primary(evidence, &documents, anchors, transcripts)?;
    match prior {
        Some(previous) if previous == raw => (),
        Some(_) => {
            return Err(invalid(
                "quota document already exists with different evidence",
            ));
        }
        None => evidence
            .create("quota.json", &raw)
            .map_err(io::Error::other)?,
    }
    Ok(raw)
}

pub(crate) fn cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(profile), Some(pins)) = (args.next(), args.next()) else {
        return Err(invalid(
            "expected provider profile, external anchors and optional transcript directory",
        ));
    };
    let transport = args.next();
    if args.next().is_some() {
        return Err(invalid("unexpected provider quota review argument"));
    }
    let provider = Directory::open(Path::new(&profile)).map_err(io::Error::other)?;
    let pins = serde_json::from_slice(&read_member(Path::new(&pins), 8192)?)?;
    let transport = transport
        .as_ref()
        .map(|path| Directory::open(Path::new(path)))
        .transpose()
        .map_err(io::Error::other)?;
    let report = review(&provider, transport.as_ref(), &pins)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn provider_preflight_must_cover_the_same_grant_generation_and_bound() -> io::Result<()> {
        let (_, _, anchors) = rows();
        let anchors: Anchors = serde_json::from_value(anchors)?;
        let home = tempfile::tempdir()?;
        let dir = Directory::open(home.path()).map_err(io::Error::other)?;
        let name = "mt013-quota-preflight.json";
        let original = json!({"fragment_source_ready":true,"wire_window":100,"generation":"8",
            "quota":{"policy_limit_bytes":200,"grant":anchors.scope.grant,"profile_sha256":anchors.scope.profile_sha256}});
        let raw = serde_json::to_vec(&original)?;
        dir.create(name, &raw).map_err(io::Error::other)?;
        let (checked, pin) = policy(&dir, &anchors.scope, anchors.reserved_bytes)?;
        assert_eq!(checked.quota.policy_limit_bytes, 200);
        assert_eq!(pin, sha256(&raw).to_string());
        for (key, changed) in [
            ("generation", json!("9")),
            ("wire_window", json!(99)),
            ("fragment_source_ready", json!(false)),
        ] {
            let mut edited = original.clone();
            edited[key] = changed;
            dir.replace(name, &serde_json::to_vec(&edited)?)
                .map_err(io::Error::other)?;
            assert!(policy(&dir, &anchors.scope, anchors.reserved_bytes).is_err());
        }
        Ok(())
    }

    fn rows() -> (Value, Value, Value) {
        let scope = json!({"role":"mac","run":"1".repeat(16),"generation":"8",
            "grant":"a".repeat(64),"profile_sha256":"b".repeat(64),"desktop_sha256":"c".repeat(64),
            "peer":"d".repeat(64),"local_identity":"e".repeat(64),"consent":"f".repeat(64)});
        let anchors = json!({"commit":"a".repeat(40),"tree":"b".repeat(40),"scope":scope,
            "reserved_bytes":100,"policy_limit_bytes":200,"transcript_sha256":null});
        let reservation = json!({"schema":1,"scope":scope,"operation":"cache/0000000000000008",
            "available":200,"reserved":100,"write":{"day":7,"pid":26,"durable_elapsed_ns":1,
            "before":null,"after":r#"{"day":7,"operations":{"cache/0000000000000008":{"reserved":100,"settled":null}}}"#}});
        let settlement = json!({"schema":1,"scope":scope,"operation":"cache/0000000000000008",
            "reserved":100,"received":10,"sent":60,"storage_ok":true,"write":{"day":8,"pid":26,
            "durable_elapsed_ns":400,
            "before":r#"{"day":7,"operations":{"cache/0000000000000008":{"reserved":100,"settled":null},"other":{"reserved":10,"settled":null}}}"#,
            "after":r#"{"day":8,"operations":{"cache/0000000000000008":{"reserved":100,"settled":70},"other":{"reserved":10,"settled":null}}}"#}});
        (reservation, settlement, anchors)
    }

    #[test]
    fn settlement_replays_the_original_open_operation_and_preserves_competing_holds()
    -> io::Result<()> {
        let (reserved, original, pins) = rows();
        let reserved = serde_json::from_value(reserved)?;
        let pins = serde_json::from_value(pins)?;
        let accepted = serde_json::from_value(original.clone())?;
        assert_eq!(replay_pair(&reserved, &accepted, &pins)?, 70);
        for (key, replacement) in [
            ("sent", json!(59)),
            ("reserved", json!(99)),
            ("operation", json!("other")),
        ] {
            let mut changed = original.clone();
            changed[key] = replacement;
            assert!(replay_pair(&reserved, &serde_json::from_value(changed)?, &pins).is_err());
        }
        let mut changed = original.clone();
        changed["write"]["before"] = original["write"]["after"].clone();
        assert!(replay_pair(&reserved, &serde_json::from_value(changed)?, &pins).is_err());
        let mut changed = original.clone();
        changed["write"]["after"] = json!(
            r#"{"day":8,"operations":{"cache/0000000000000008":{"reserved":100,"settled":70}}}"#
        );
        assert!(replay_pair(&reserved, &serde_json::from_value(changed)?, &pins).is_err());
        let mut changed = original;
        changed["scope"]["generation"] = json!("9");
        assert!(replay_pair(&reserved, &serde_json::from_value(changed)?, &pins).is_err());
        Ok(())
    }
}
