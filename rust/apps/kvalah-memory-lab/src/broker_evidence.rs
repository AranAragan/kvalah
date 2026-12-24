//! Offline correlation of the broker's observed AppContainer with its signed page seal.
use crate::{
    hash, hex, parse_id,
    receiver_evidence::{access_denials_match, decimal_id},
    short_pages::{Selection, StoreReadObservation},
    verify_page_proof,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;

pub const BROKER_MEMORY_LIMIT_BYTES: usize = 256 << 20;

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerAnchor {
    pub generation: String,
    pub route: String,
    pub selection: Selection,
    pub parent_pid: u32,
    pub max_cpu_pct: u8,
    pub binary_sha256: String,
    pub appcontainer_sid_sha256: String,
    pub certificate_sha256: String,
    pub observations_sha256: String,
    pub page_seal_sha256: String,
    pub first_object: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    appcontainer_launch: bool,
    pid: u32,
    parent: u32,
    creation_ticks: String,
    binary_sha256: String,
    appcontainer_sid_sha256: String,
    capabilities: u32,
    handles: u32,
    cpu_pct: u8,
    job_member_count: u32,
    memory_limit_bytes: usize,
    action: String,
    no_child_process_creation: bool,
    detached: bool,
    generation: String,
    boot_ms: u64,
    before_resume_ns: u64,
    denial_controls_present: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Terminal {
    appcontainer_terminal: bool,
    pid: u32,
    exit: u32,
    job_member_count: u32,
    job_active: u32,
    job_drained: bool,
    #[serde(rename = "job_rechecks")]
    _job_rechecks: u32,
    generation: String,
    boot_ms: u64,
    exit_observed_ns: u64,
    job_empty_observed_ns: u64,
}

#[derive(Serialize)]
pub struct VerifiedBroker {
    pub observations_sha256: String,
    pub page_seal_sha256: String,
    pub generation: String,
    pub pid: u32,
    pub parent_pid: u32,
    pub image_sha256: String,
    pub pages: usize,
    pub before_resume_ns: u64,
    pub first_store_read: StoreReadObservation,
    pub exit_observed_ns: u64,
    pub job_empty_observed_ns: u64,
    #[serde(skip)]
    pub(crate) proof: Value,
}

fn require(valid: bool, reason: &'static str) -> io::Result<()> {
    valid
        .then_some(())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, reason))
}

pub fn verify(
    observations: &[u8],
    certificate: &[u8],
    page_seal: &[u8],
    expected: &BrokerAnchor,
) -> io::Result<VerifiedBroker> {
    require(
        observations.len() <= 4096
            && certificate.len() <= 1024
            && page_seal.len() as u64 <= crate::CAMPAIGN_PROOF_LIMIT
            && hex(&hash(observations)) == expected.observations_sha256
            && hex(&hash(certificate)) == expected.certificate_sha256
            && hex(&hash(page_seal)) == expected.page_seal_sha256,
        "broker lifecycle, certificate or page seal differs from independent anchors",
    )?;
    for value in [
        &expected.route,
        &expected.binary_sha256,
        &expected.appcontainer_sid_sha256,
        &expected.first_object,
    ] {
        parse_id(value)?;
    }
    let text = std::str::from_utf8(observations).map_err(io::Error::other)?;
    let mut lines = text.lines();
    let (Some(launch), Some(terminal), None) = (lines.next(), lines.next(), lines.next()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected original broker launch and terminal records",
        ));
    };
    let launch: Launch = serde_json::from_str(launch)?;
    let terminal: Terminal = serde_json::from_str(terminal)?;
    require(
        decimal_id(&expected.generation)
            && (1..=25).contains(&expected.max_cpu_pct)
            && launch.appcontainer_launch
            && decimal_id(&launch.creation_ticks)
            && launch.generation == expected.generation
            && launch.parent == expected.parent_pid
            && launch.parent != 0
            && launch.pid != 0
            && launch.pid != launch.parent
            && launch.binary_sha256 == expected.binary_sha256
            && launch.appcontainer_sid_sha256 == expected.appcontainer_sid_sha256
            && launch.action == "assemble-short"
            && launch.no_child_process_creation
            && launch.capabilities == 0
            && launch.handles == 0
            && launch.job_member_count == 1
            && launch.memory_limit_bytes == BROKER_MEMORY_LIMIT_BYTES
            && (1..=expected.max_cpu_pct).contains(&launch.cpu_pct)
            && launch.denial_controls_present
            && launch.detached,
        "broker launch differs from the pinned AppContainer, generation or image",
    )?;
    require(
        terminal.appcontainer_terminal
            && terminal.generation == expected.generation
            && terminal.pid == launch.pid
            && terminal.exit == 0
            && terminal.job_member_count == 1
            && terminal.job_active == 0
            && terminal.job_drained
            && terminal.boot_ms >= launch.boot_ms,
        "broker terminal differs or its Job has no empty observation",
    )?;
    let proof = verify_page_proof(certificate, page_seal)?;
    let selection = serde_json::to_value(expected.selection)?;
    let pages = proof["pages"]
        .as_array()
        .ok_or_else(|| io::Error::other("broker pages are missing"))?;
    let first_position = &pages
        .first()
        .ok_or_else(|| io::Error::other("broker pages are empty"))?["positions"][0];
    let page_count = pages.len();
    require(
        proof["broker"] == true
            && proof["pid"] == launch.pid
            && proof["generation"] == expected.generation
            && proof["route"] == expected.route
            && proof["selection"] == selection
            && page_count == expected.selection.indices().len()
            && first_position["position"] == 0
            && first_position["object"] == expected.first_object
            && proof["denials"]
                .as_array()
                .is_some_and(|rows| access_denials_match(rows)),
        "signed broker seal differs from the qualification or its first authorized fragment",
    )?;
    let first_store_read: StoreReadObservation =
        serde_json::from_value(proof["first_store_read"].clone())?;
    first_store_read.verify(launch.pid, &expected.first_object)?;
    first_store_read.verify_qpc_lifetime(
        launch.before_resume_ns,
        terminal.exit_observed_ns,
        terminal.job_empty_observed_ns,
    )?;
    Ok(VerifiedBroker {
        observations_sha256: expected.observations_sha256.clone(),
        page_seal_sha256: expected.page_seal_sha256.clone(),
        generation: expected.generation.clone(),
        pid: launch.pid,
        parent_pid: launch.parent,
        image_sha256: launch.binary_sha256,
        pages: page_count,
        before_resume_ns: launch.before_resume_ns,
        first_store_read,
        exit_observed_ns: terminal.exit_observed_ns,
        job_empty_observed_ns: terminal.job_empty_observed_ns,
        proof,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bad,
        identity::certificate,
        receiver_evidence::DENIAL_CONTROLS,
        signed_pages::{SignedPageProof, page_message},
    };
    use ring::{
        rand::SystemRandom,
        signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
    };
    use serde_json::{Value, json};

    #[test]
    fn broker_lifecycle_and_signed_first_fragment_cannot_be_mixed() -> io::Result<()> {
        let rng = SystemRandom::new();
        let scheme = &ECDSA_P256_SHA256_ASN1_SIGNING;
        let private = EcdsaKeyPair::generate_pkcs8(scheme, &rng).map_err(|_| bad())?;
        let signer = EcdsaKeyPair::from_pkcs8(scheme, private.as_ref(), &rng).map_err(|_| bad())?;
        let leaf = certificate(&signer)?;
        let mut expected = BrokerAnchor {
            generation: "7".into(),
            route: "11".repeat(32),
            selection: Selection::ScoreShort,
            parent_pid: 20,
            max_cpu_pct: 24,
            binary_sha256: "22".repeat(32),
            appcontainer_sid_sha256: "33".repeat(32),
            certificate_sha256: hex(&hash(&leaf)),
            observations_sha256: String::new(),
            page_seal_sha256: String::new(),
            first_object: "44".repeat(32),
        };
        let launch = json!({
            "appcontainer_launch":true,"pid":21,"parent":20,"creation_ticks":"100000",
            "binary_sha256":expected.binary_sha256,"appcontainer_sid_sha256":expected.appcontainer_sid_sha256,
            "capabilities":0,"handles":0,"cpu_pct":21,"job_member_count":1,
            "memory_limit_bytes":BROKER_MEMORY_LIMIT_BYTES,"action":"assemble-short",
            "no_child_process_creation":true,"detached":true,"generation":"7",
            "boot_ms":100,"before_resume_ns":100000000,"denial_controls_present":true
        });
        let terminal = json!({
            "appcontainer_terminal":true,"pid":21,"exit":0,"job_member_count":1,
            "job_active":0,"job_drained":true,"job_rechecks":0,"generation":"7","boot_ms":104,
            "exit_observed_ns":103000000,"job_empty_observed_ns":104000000
        });
        let receipt = json!({
            "broker":true,"pid":21,"generation":"7","route":expected.route,"selection":expected.selection,
            "denials":DENIAL_CONTROLS.map(|role| json!({"role":role,"source":"win32","code":5})),
            "pages":[{"positions":[{"position":0,"object":expected.first_object}]}],
            "first_store_read":{"pid":21,"object":expected.first_object,"bytes":3072,
                "started_ns":101000000,"finished_ns":102000000,"clock":"windows_qpc"}
        });
        let sign = |receipt: Value| -> io::Result<Vec<u8>> {
            let signature = signer
                .sign(&rng, &page_message(&receipt)?)
                .map_err(|_| bad())?;
            Ok(serde_json::to_vec(&SignedPageProof {
                receipt,
                signature: signature.as_ref().to_vec(),
            })?)
        };
        let records = format!("{launch}\n{terminal}\n");
        let seal = sign(receipt.clone())?;
        expected.observations_sha256 = hex(&hash(records.as_bytes()));
        expected.page_seal_sha256 = hex(&hash(&seal));
        let report = verify(records.as_bytes(), &leaf, &seal, &expected)?;
        assert_eq!(
            (report.pid, report.pages, report.first_store_read.bytes),
            (21, 1, 3072)
        );

        assert!(verify(records.trim_end().as_bytes(), &leaf, &seal, &expected).is_err());
        for (field, value) in [
            ("exit_observed_ns", json!(101900000)),
            ("job_active", json!(1)),
            ("generation", json!("6")),
        ] {
            let mut changed = terminal.clone();
            changed[field] = value;
            let records = format!("{launch}\n{changed}\n");
            expected.observations_sha256 = hex(&hash(records.as_bytes()));
            assert!(
                verify(records.as_bytes(), &leaf, &seal, &expected).is_err(),
                "{field}"
            );
        }
        expected.observations_sha256 = hex(&hash(records.as_bytes()));
        for (field, value) in [
            ("route", json!("99".repeat(32))),
            ("pid", json!(20)),
            ("denials", json!([])),
            (
                "first_store_read",
                json!({"pid":21,"object":expected.first_object,"bytes":3072,"started_ns":100,"finished_ns":200}),
            ),
        ] {
            let mut changed = receipt.clone();
            changed[field] = value;
            let seal = sign(changed)?;
            expected.page_seal_sha256 = hex(&hash(&seal));
            assert!(
                verify(records.as_bytes(), &leaf, &seal, &expected).is_err(),
                "{field}"
            );
        }
        Ok(())
    }
}
