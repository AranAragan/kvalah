//! Software gate from a verified fragment read to a page and its CUDA use.
//! Nothing here grants consent, starts a model, opens a product connection,
//! or debits quota. A stand check is readiness, never a physical PASS.
use crate::{
    LEN, bad, check, hash, hex, parse_id,
    short_pages::{Role, Selection},
    vector,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io;

pub const LAUNCHER_DENIAL: &str = "isolated_distributed_launcher_unavailable";

const PAGE0_ROLES: [Role; 7] = [
    Role::Rog,
    Role::Rog,
    Role::Mac,
    Role::Msi,
    Role::Mac,
    Role::Rog,
    Role::Msi,
];

fn deny(detail: &'static str) -> io::Error {
    io::Error::other(detail)
}

fn hex_id(value: &str) -> io::Result<()> {
    parse_id(value).map(|_| ())
}

fn selection_of(proof: &Value) -> io::Result<Selection> {
    match proof["selection"].as_str() {
        Some("score-short") => Ok(Selection::ScoreShort),
        Some("score-short-four") => Ok(Selection::ScoreShortFour),
        _ => Err(bad()),
    }
}

fn generation_of(value: &Value) -> io::Result<&str> {
    let text = value.as_str().ok_or_else(bad)?;
    let parsed = text.parse::<u64>().map_err(|_| bad())?;
    check(parsed > 0 && parsed.to_string() == text)?;
    Ok(text)
}

/// Build the only page list a short CUDA process is allowed to read.
/// The caller must already have verified the broker signature.
pub fn cuda_bind_bytes(proof: &Value) -> io::Result<Vec<u8>> {
    check(proof["broker"] == true)?;
    let selection = selection_of(proof)?;
    hex_id(proof["route"].as_str().ok_or_else(bad)?)?;
    generation_of(&proof["generation"])?;
    let pages = proof["pages"].as_array().ok_or_else(bad)?;
    check(pages.len() == selection.indices().len())?;
    let mut listed = Vec::with_capacity(pages.len());
    for (ordinal, page) in pages.iter().enumerate() {
        let (source_index, digest, count) = selection.source_page(ordinal)?;
        let positions = page["positions"].as_array().ok_or_else(bad)?;
        check(
            page["i"] == ordinal
                && page["source_index"] == source_index
                && page["row_digest"] == digest
                && page["bytes"] == count * LEN
                && positions.len() == count,
        )?;
        let mut roles = Vec::with_capacity(count);
        for (index, position) in positions.iter().enumerate() {
            check(position["position"] == index)?;
            hex_id(position["object"].as_str().ok_or_else(bad)?)?;
            let role: Role = serde_json::from_value(position["role"].clone()).map_err(|_| bad())?;
            roles.push(role);
        }
        if source_index == 0 {
            check(roles.as_slice() == PAGE0_ROLES.as_slice())?;
        }
        listed.push(json!({"digest": digest, "bytes": count * LEN}));
    }
    Ok(serde_json::to_vec(&json!({
        "schema": 1,
        "grants": false,
        "model_started_by_bind": false,
        "opens_connection": false,
        "quota_debited": false,
        "generation": proof["generation"],
        "route": proof["route"],
        "selection": proof["selection"],
        "pages": listed,
    }))?)
}

/// Confirm the bytes about to be applied are exactly the bound pages.
pub fn verify_cuda_bind(bind: &[u8], pages: &[Vec<u8>]) -> io::Result<()> {
    check(bind.len() <= 8192 && !pages.is_empty() && pages.len() <= 3)?;
    let value: Value = serde_json::from_slice(bind)?;
    let listed = value["pages"].as_array().ok_or_else(bad)?;
    check(
        value["schema"] == 1
            && value["grants"] == false
            && value["model_started_by_bind"] == false
            && value["opens_connection"] == false
            && value["quota_debited"] == false
            && listed.len() == pages.len(),
    )?;
    generation_of(&value["generation"])?;
    hex_id(value["route"].as_str().ok_or_else(bad)?)?;
    selection_of(&value)?;
    for (item, page) in listed.iter().zip(pages) {
        let (fragments, trailing) = page.as_chunks::<LEN>();
        check(
            trailing.is_empty()
                && !fragments.is_empty()
                && item["bytes"] == page.len()
                && item["digest"] == hex(&hash(page)),
        )?;
        for fragment in fragments {
            vector(fragment, &hash(fragment))?;
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
pub struct PageUse {
    pub bound: bool,
    pub quota_debited: bool,
    pub model_started: bool,
    pub connection_opened: bool,
}

#[derive(Clone, Debug)]
pub struct VerifiedRead {
    pub role: Role,
    pub object: String,
    pub generation: String,
    pub bytes: usize,
}

#[derive(Clone, Debug)]
pub struct CudaObservation {
    pub generation: String,
    pub route: String,
    pub selection: Selection,
    pub row: usize,
    pub source_index: usize,
    pub row_hash: String,
    pub digest: String,
    pub read_bytes: usize,
    pub hits: usize,
    pub page_tensor_device: String,
    pub compute_device: String,
    pub logits: Vec<f64>,
}

/// Bind one CUDA observation to the signed page and the fragment reads that built it.
/// An ambiguous or mismatched page is not a CUDA admission.
pub fn admit_cuda_use(
    proof: &Value,
    reads: &[VerifiedRead],
    observation: &CudaObservation,
) -> io::Result<PageUse> {
    check(proof["broker"] == true && proof["generation"] == observation.generation)?;
    check(proof["route"] == observation.route)?;
    let selection = selection_of(proof)?;
    check(selection == observation.selection)?;
    let pages = proof["pages"].as_array().ok_or_else(bad)?;
    check(pages.len() == selection.indices().len())?;
    let mut matched = pages.iter().filter(|page| page["i"] == observation.row);
    let page = matched.next().ok_or_else(bad)?;
    check(matched.next().is_none())?;
    let (source_index, digest, count) = selection.source_page(observation.row)?;
    check(
        page["source_index"] == source_index
            && observation.source_index == source_index
            && page["row"] == observation.row_hash
            && page["row_digest"] == digest
            && observation.digest == digest
            && page["bytes"] == observation.read_bytes
            && observation.read_bytes == count * LEN
            && observation.hits == count
            && observation.hits * LEN == observation.read_bytes
            && observation.page_tensor_device == "cuda:0"
            && observation.compute_device == "cuda:0"
            && observation.logits.len() == 4
            && observation.logits.iter().all(|value| value.is_finite()),
    )?;
    let positions = page["positions"].as_array().ok_or_else(bad)?;
    check(positions.len() == count)?;
    for (index, position) in positions.iter().enumerate() {
        let role: Role = serde_json::from_value(position["role"].clone()).map_err(|_| bad())?;
        let object = position["object"].as_str().ok_or_else(bad)?;
        hex_id(object)?;
        check(position["position"] == index && position["read"]["object"] == object)?;
        let mut found = reads.iter().filter(|read| {
            read.role == role && read.object == object && read.generation == observation.generation
        });
        let read = found
            .next()
            .ok_or_else(|| deny("CUDA page is not bound to a verified fragment read"))?;
        check(found.next().is_none() && read.bytes == LEN)?;
    }
    Ok(PageUse {
        bound: true,
        quota_debited: false,
        model_started: false,
        connection_opened: false,
    })
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct OneReceipt {
    schema: u32,
    generation: String,
    profile: String,
    route: String,
    identity: String,
    input: String,
    page_digest: String,
    logits: u32,
    fresh: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct S21Readiness {
    schema: u32,
    identity: String,
    identity_matches: bool,
    artifact_present: bool,
    contract_compatible: bool,
    screen_observed: Option<bool>,
}

fn parse_one(bytes: &[u8]) -> io::Result<OneReceipt> {
    check(bytes.len() <= 8192)?;
    let receipt: OneReceipt = serde_json::from_slice(bytes)?;
    let (_, digest, count) = Selection::ScoreShort.source_page(0)?;
    check(
        receipt.schema == 1
            && receipt.fresh
            && receipt.logits == 4
            && receipt.input == Selection::ScoreShort.input()
            && receipt.page_digest == digest
            && receipt.profile == receipt.identity,
    )?;
    generation_of(&Value::String(receipt.generation.clone()))?;
    hex_id(&receipt.route)?;
    hex_id(&receipt.identity)?;
    check(count == 7)?;
    Ok(receipt)
}

/// Receipt written after a verified `one` page. It does not authorize `[1,2,3]`.
pub fn one_receipt_bytes(proof: &Value, identity: &str) -> io::Result<Vec<u8>> {
    check(selection_of(proof)? == Selection::ScoreShort)?;
    let generation = generation_of(&proof["generation"])?;
    let route = proof["route"].as_str().ok_or_else(bad)?;
    hex_id(route)?;
    hex_id(identity)?;
    let pages = proof["pages"].as_array().ok_or_else(bad)?;
    let (source_index, digest, count) = Selection::ScoreShort.source_page(0)?;
    check(
        pages.len() == 1
            && pages[0]["source_index"] == source_index
            && pages[0]["row_digest"] == digest
            && pages[0]["bytes"] == count * LEN,
    )?;
    let receipt = OneReceipt {
        schema: 1,
        generation: generation.to_owned(),
        profile: identity.to_owned(),
        route: route.to_owned(),
        identity: identity.to_owned(),
        input: Selection::ScoreShort.input().to_owned(),
        page_digest: digest.to_owned(),
        logits: 4,
        fresh: true,
    };
    Ok(serde_json::to_vec(&receipt)?)
}

/// A matching fresh receipt means the one-step is already complete.
/// The caller must resume from the sealed page and must not run it again.
pub fn require_reusable_one(record: &[u8], generation: &str, route: &str) -> io::Result<()> {
    let receipt = parse_one(record)?;
    if receipt.generation != generation || receipt.route != route {
        return Err(deny(
            "completed one receipt is stale or does not match this generation",
        ));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub struct Transition {
    pub step: &'static str,
    pub repeat_completed: bool,
    pub screen: &'static str,
    pub granted: bool,
    pub quota_debited: bool,
}

/// Admit `[1,2,3]` only after a verified `one` receipt and S21 readiness.
/// This does not repeat the completed one-step and does not grant resources.
pub fn require_four(receipt: &[u8], readiness: &[u8]) -> io::Result<Transition> {
    check(readiness.len() <= 4096)?;
    let receipt = parse_one(receipt)?;
    let ready: S21Readiness = serde_json::from_slice(readiness)?;
    if ready.schema != 1
        || ready.identity != receipt.identity
        || !ready.identity_matches
        || !ready.artifact_present
        || !ready.contract_compatible
    {
        return Err(deny(
            "score-short-four requires a verified one receipt and S21 readiness",
        ));
    }
    let screen = match ready.screen_observed {
        Some(false) => return Err(deny("S21 screen lock was observed")),
        Some(true) => "on",
        None => "not-observed",
    };
    Ok(Transition {
        step: "run-four",
        repeat_completed: false,
        screen,
        granted: false,
        quota_debited: false,
    })
}

#[derive(Clone, Copy, Debug)]
pub struct NodeExpect {
    pub role: Role,
    pub device_present: bool,
    pub artifact_present: bool,
    pub contract_compatible: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Gap {
    pub role: String,
    pub missing: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ConfigReport {
    pub kind: &'static str,
    pub physical: &'static str,
    pub granted: bool,
    pub model_started: bool,
    pub product_connection_opened: bool,
    pub quota_debited: bool,
    pub missing: Vec<Gap>,
}

/// Configuration check. It never grants, starts, connects, or debits.
pub fn check_configuration(nodes: &[NodeExpect]) -> ConfigReport {
    let mut missing = Vec::new();
    if nodes.is_empty() {
        missing.push(Gap {
            role: "roster".into(),
            missing: "roster".into(),
        });
    }
    let mut seen = Vec::new();
    for node in nodes {
        let role = node.role.name();
        if seen.contains(&role) {
            missing.push(Gap {
                role: role.into(),
                missing: "roster".into(),
            });
            continue;
        }
        seen.push(role);
        for (present, kind) in [
            (node.device_present, "device"),
            (node.artifact_present, "artifact"),
            (node.contract_compatible, "contract"),
        ] {
            if !present {
                missing.push(Gap {
                    role: role.into(),
                    missing: kind.into(),
                });
            }
        }
    }
    missing.sort();
    ConfigReport {
        kind: "stand-readiness",
        physical: "NOT_RUN",
        granted: false,
        model_started: false,
        product_connection_opened: false,
        quota_debited: false,
        missing,
    }
}

#[derive(Clone, Debug)]
pub struct Portion {
    pub mode: String,
    pub rows: usize,
    pub runs: u32,
    pub ordered: bool,
    pub isolation_proven: bool,
    pub verified_cache_rows: u32,
    pub separate_quota: bool,
    pub generation: u64,
    pub previous_generation: Option<u64>,
    pub identity_proven: bool,
    pub receipt_fresh: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortionDecision {
    pub portion_prepared: bool,
    pub full_run_allowed: bool,
    pub full_run_started: bool,
    pub launcher_denial: &'static str,
    pub reason: &'static str,
}

fn portion(prepared: bool, reason: &'static str) -> PortionDecision {
    PortionDecision {
        portion_prepared: prepared,
        full_run_allowed: false,
        full_run_started: false,
        launcher_denial: LAUNCHER_DENIAL,
        reason,
    }
}

/// Prepare one bounded short portion. The 128-row launcher denial stays in place.
pub fn assess_portion(request: &Portion) -> PortionDecision {
    if request.runs != 1 {
        return portion(false, "series");
    }
    if request.rows >= 128 {
        return portion(false, "full-run");
    }
    let expected = match request.mode.as_str() {
        "score-short" => Some(1),
        "score-short-four" => Some(3),
        _ => None,
    };
    if expected != Some(request.rows) {
        return portion(false, "row-count");
    }
    if !request.ordered {
        return portion(false, "unordered");
    }
    if !request.isolation_proven {
        return portion(false, "isolation");
    }
    if request.verified_cache_rows != 0 {
        return portion(false, "cache");
    }
    if !request.separate_quota {
        return portion(false, "quota");
    }
    if request.generation == 0
        || request
            .previous_generation
            .is_some_and(|previous| previous == 0 || request.generation <= previous)
    {
        return portion(false, "generation");
    }
    if !request.identity_proven {
        return portion(false, "identity");
    }
    if !request.receipt_fresh {
        return portion(false, "stale");
    }
    portion(true, "prepared")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finite() -> Vec<u8> {
        vec![0; LEN]
    }

    fn proof_one(objects: &[&str]) -> Value {
        let (source_index, digest, count) = Selection::ScoreShort.source_page(0).unwrap();
        let positions: Vec<_> = objects
            .iter()
            .enumerate()
            .map(|(position, object)| {
                json!({
                    "position": position,
                    "role": PAGE0_ROLES[position],
                    "object": object,
                    "read": {"object": object},
                })
            })
            .collect();
        assert_eq!(positions.len(), count);
        json!({
            "broker": true,
            "generation": "7",
            "route": "ab".repeat(32),
            "selection": "score-short",
            "pages": [{
                "i": 0,
                "source_index": source_index,
                "row": "cd".repeat(32),
                "row_digest": digest,
                "bytes": count * LEN,
                "positions": positions,
            }],
        })
    }

    fn objects() -> Vec<String> {
        (0..7)
            .map(|index| format!("{index:02x}{}", "11".repeat(31)))
            .collect()
    }

    fn ready_portion() -> Portion {
        Portion {
            mode: "score-short".into(),
            rows: 1,
            runs: 1,
            ordered: true,
            isolation_proven: true,
            verified_cache_rows: 0,
            separate_quota: true,
            generation: 4,
            previous_generation: Some(3),
            identity_proven: true,
            receipt_fresh: true,
        }
    }

    fn bind_for(page: &[u8]) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "schema": 1,
            "grants": false,
            "model_started_by_bind": false,
            "opens_connection": false,
            "quota_debited": false,
            "generation": "7",
            "route": "ab".repeat(32),
            "selection": "score-short",
            "pages": [{"digest": hex(&hash(page)), "bytes": page.len()}],
        }))
        .unwrap()
    }

    #[test]
    fn bind_rejects_a_swapped_or_non_finite_page_and_grants_nothing() {
        let ids = objects();
        let proof = proof_one(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        let pinned = cuda_bind_bytes(&proof).unwrap();
        let document: Value = serde_json::from_slice(&pinned).unwrap();
        let (_, digest, _) = Selection::ScoreShort.source_page(0).unwrap();
        assert_eq!(document["pages"][0]["digest"], digest);
        assert_eq!(document["grants"], false);
        assert_eq!(document["quota_debited"], false);
        let page = finite().repeat(7);
        let bind = bind_for(&page);
        verify_cuda_bind(&bind, std::slice::from_ref(&page)).unwrap();
        let mut swapped = page.clone();
        swapped[0] = 1;
        assert!(verify_cuda_bind(&bind, &[swapped]).is_err());
        let mut non_finite = page.clone();
        non_finite[1] = 0x7c;
        assert!(verify_cuda_bind(&bind, &[non_finite]).is_err());
        let mut granted: Value = serde_json::from_slice(&bind).unwrap();
        granted["grants"] = json!(true);
        assert!(verify_cuda_bind(&serde_json::to_vec(&granted).unwrap(), &[page]).is_err());
        let mut wrong_length = proof.clone();
        wrong_length["pages"][0]["row_digest"] = json!("ab".repeat(32));
        assert!(cuda_bind_bytes(&wrong_length).is_err());
    }

    #[test]
    fn cuda_use_requires_the_verified_reads_and_exact_page() {
        let ids = objects();
        let proof = proof_one(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        let (_, digest, count) = Selection::ScoreShort.source_page(0).unwrap();
        let reads: Vec<_> = ids
            .iter()
            .zip(PAGE0_ROLES)
            .map(|(object, role)| VerifiedRead {
                role,
                object: object.clone(),
                generation: "7".into(),
                bytes: LEN,
            })
            .collect();
        let observation = CudaObservation {
            generation: "7".into(),
            route: "ab".repeat(32),
            selection: Selection::ScoreShort,
            row: 0,
            source_index: 0,
            row_hash: "cd".repeat(32),
            digest: digest.into(),
            read_bytes: count * LEN,
            hits: count,
            page_tensor_device: "cuda:0".into(),
            compute_device: "cuda:0".into(),
            logits: vec![0.0, 1.0, -1.0, 0.5],
        };
        let used = admit_cuda_use(&proof, &reads, &observation).unwrap();
        assert!(used.bound);
        assert!(!used.quota_debited && !used.model_started && !used.connection_opened);
        let mut other = observation.clone();
        other.digest = "ff".repeat(32);
        assert!(admit_cuda_use(&proof, &reads, &other).is_err());
        let mut device = observation.clone();
        device.page_tensor_device = "cpu".into();
        assert!(admit_cuda_use(&proof, &reads, &device).is_err());
        let mut logit = observation.clone();
        logit.logits[0] = f64::NAN;
        assert!(admit_cuda_use(&proof, &reads, &logit).is_err());
        let mut short = reads.clone();
        short.pop();
        assert!(admit_cuda_use(&proof, &short, &observation).is_err());
        let mut duplicate = proof.clone();
        let extra = duplicate["pages"][0].clone();
        duplicate["pages"].as_array_mut().unwrap().push(extra);
        assert!(admit_cuda_use(&duplicate, &reads, &observation).is_err());
    }

    #[test]
    fn four_follows_a_verified_one_receipt_without_repeating_it() {
        let ids = objects();
        let proof = proof_one(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        let identity = "ee".repeat(32);
        let receipt = one_receipt_bytes(&proof, &identity).unwrap();
        require_reusable_one(&receipt, "7", &"ab".repeat(32)).unwrap();
        assert!(require_reusable_one(&receipt, "8", &"ab".repeat(32)).is_err());
        let mut stale: Value = serde_json::from_slice(&receipt).unwrap();
        stale["fresh"] = json!(false);
        assert!(
            require_reusable_one(&serde_json::to_vec(&stale).unwrap(), "7", &"ab".repeat(32))
                .is_err()
        );
        let ready = json!({
            "schema": 1,
            "identity": identity,
            "identity_matches": true,
            "artifact_present": true,
            "contract_compatible": true,
            "screen_observed": null,
        });
        let transition = require_four(&receipt, &serde_json::to_vec(&ready).unwrap()).unwrap();
        assert_eq!(
            transition,
            Transition {
                step: "run-four",
                repeat_completed: false,
                screen: "not-observed",
                granted: false,
                quota_debited: false,
            }
        );
        assert!(require_four(&[], &serde_json::to_vec(&ready).unwrap()).is_err());
        let mut locked = ready.clone();
        locked["screen_observed"] = json!(false);
        assert!(require_four(&receipt, &serde_json::to_vec(&locked).unwrap()).is_err());
        let mut other = ready.clone();
        other["identity_matches"] = json!(false);
        assert!(require_four(&receipt, &serde_json::to_vec(&other).unwrap()).is_err());
    }

    #[test]
    fn configuration_check_grants_nothing_and_is_not_a_physical_pass() {
        let report = check_configuration(&[NodeExpect {
            role: Role::Rog,
            device_present: false,
            artifact_present: true,
            contract_compatible: false,
        }]);
        assert_eq!(report.kind, "stand-readiness");
        assert_eq!(report.physical, "NOT_RUN");
        assert!(!report.granted && !report.model_started);
        assert!(!report.product_connection_opened && !report.quota_debited);
        assert_eq!(
            report.missing,
            vec![
                Gap {
                    role: "rog".into(),
                    missing: "contract".into(),
                },
                Gap {
                    role: "rog".into(),
                    missing: "device".into(),
                },
            ]
        );
        let ready = check_configuration(&[
            NodeExpect {
                role: Role::Msi,
                device_present: true,
                artifact_present: true,
                contract_compatible: true,
            },
            NodeExpect {
                role: Role::S21,
                device_present: true,
                artifact_present: true,
                contract_compatible: true,
            },
        ]);
        assert!(ready.missing.is_empty());
        assert_eq!(ready.physical, "NOT_RUN");
        assert!(!ready.granted);
        assert_eq!(check_configuration(&[]).missing[0].missing, "roster");
    }

    #[test]
    fn bounded_portion_keeps_the_full_run_denial() {
        let prepared = assess_portion(&ready_portion());
        assert!(prepared.portion_prepared);
        assert!(!prepared.full_run_allowed && !prepared.full_run_started);
        assert_eq!(prepared.launcher_denial, LAUNCHER_DENIAL);
        let mut full = ready_portion();
        full.rows = 128;
        full.mode = "score-local".into();
        let denied = assess_portion(&full);
        assert!(!denied.portion_prepared && !denied.full_run_allowed);
        assert_eq!(denied.launcher_denial, LAUNCHER_DENIAL);
        assert_eq!(denied.reason, "full-run");
        let mut series = ready_portion();
        series.runs = 16;
        assert_eq!(assess_portion(&series).reason, "series");
        assert!(!assess_portion(&series).full_run_started);
        let mut stale = ready_portion();
        stale.receipt_fresh = false;
        assert_eq!(assess_portion(&stale).reason, "stale");
        let mut unknown = ready_portion();
        unknown.identity_proven = false;
        assert_eq!(assess_portion(&unknown).reason, "identity");
        let mut cache = ready_portion();
        cache.verified_cache_rows = 1;
        assert_eq!(assess_portion(&cache).reason, "cache");
        let mut rolled = ready_portion();
        rolled.previous_generation = Some(4);
        assert_eq!(assess_portion(&rolled).reason, "generation");
        let mut unordered = ready_portion();
        unordered.ordered = false;
        assert_eq!(assess_portion(&unordered).reason, "unordered");
        let mut four = ready_portion();
        four.mode = "score-short-four".into();
        four.rows = 3;
        assert!(assess_portion(&four).portion_prepared);
        four.rows = 128;
        assert_eq!(assess_portion(&four).reason, "full-run");
        assert_eq!(
            assess_portion(&four).launcher_denial,
            "isolated_distributed_launcher_unavailable"
        );
    }
}
