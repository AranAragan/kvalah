//! Verify the protected receiver, broker and CUDA lifetimes of one short qualification.
use crate::{
    ReadGrant,
    broker_evidence::{self, BrokerAnchor, VerifiedBroker},
    campaign_evidence::Scope,
    cuda_evidence::{self, LauncherBinding},
    hash, hex,
    receiver_evidence::{self, DENIAL_CONTROLS, ReceiverAnchor, VerifiedReceiver},
    short_campaign::{CudaReceiptAnchor, SCORE_REFERENCE, anchored_cuda_receipt},
    short_pages::{Role, Selection},
    traffic_evidence::{Transcript, check_pinned},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

const PEERS: [Role; 3] = [Role::Rog, Role::Mac, Role::S21];

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CudaAnchor {
    pub launcher: LauncherBinding,
    pub diagnostics_sha256: String,
    pub receipt: CudaReceiptAnchor,
}

/// Trusted bindings for a single, already completed cache qualification.
#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IsolationAnchor {
    pub broker: BrokerAnchor,
    pub receivers: BTreeMap<Role, ReceiverAnchor>,
    pub cuda: CudaAnchor,
}

#[derive(Serialize)]
pub struct VerifiedChain {
    pub broker: VerifiedBroker,
    pub receivers: BTreeMap<Role, VerifiedReceiver>,
    pub cuda: cuda_evidence::Observation,
    pub cuda_read_object: String,
}

impl VerifiedChain {
    /// Derive the registered summary from checked process identities and QPC observations.
    pub fn summary(&self, scope: &Scope, anchors: &IsolationAnchor) -> Value {
        let broker = &self.broker;
        let cuda = &self.cuda;
        let mut processes = vec![
            process_row(
                "broker",
                None,
                broker.pid,
                broker.parent_pid,
                &broker.image_sha256,
                (&broker.first_store_read.object, None),
                [
                    broker.before_resume_ns,
                    broker.first_store_read.started_ns,
                    broker.exit_observed_ns,
                    broker.job_empty_observed_ns,
                ],
            ),
            process_row(
                "cuda",
                None,
                cuda.pid,
                cuda.parent_pid,
                &cuda.image_sha256,
                (&self.cuda_read_object, None),
                [
                    cuda.before_resume_ns,
                    cuda.first_read_ns,
                    cuda.exited_ns,
                    cuda.empty_job_ns,
                ],
            ),
        ];
        processes.extend(self.receivers.iter().map(|(role, read)| {
            process_row(
                "read-helper",
                Some(role.name()),
                read.pid,
                read.parent_pid,
                &read.binary_sha256,
                (
                    &read.read_object,
                    Some(&anchors.receivers[role].provider_cert_sha256),
                ),
                [
                    read.before_resume_ns,
                    read.read_started_ns,
                    read.exit_observed_ns,
                    read.job_empty_observed_ns,
                ],
            )
        }));
        let receivers: BTreeMap<_, _> = self
            .receivers
            .iter()
            .map(|(role, read)| (role.name(), &read.observations_sha256))
            .collect();
        json!({
            "scope":scope,"processes":processes,
            "primary":{
                "broker_observations_sha256":broker.observations_sha256,
                "page_seal_sha256":broker.page_seal_sha256,
                "receiver_observations_sha256":receivers,
                "cuda_receipt_sha256":anchors.cuda.receipt.receipt_sha256,
                "cuda_launcher_sha256":anchors.cuda.diagnostics_sha256,
            }
        })
    }
}

fn process_row(
    role: &str,
    peer: Option<&str>,
    pid: u32,
    parent: u32,
    image: &str,
    fragment: (&str, Option<&str>),
    times_ns: [u64; 4],
) -> Value {
    let [start, read, exit, empty_job] = times_ns.map(|ns| ns / 1_000_000);
    let denied: serde_json::Map<String, Value> = DENIAL_CONTROLS
        .into_iter()
        .map(|name| (name.into(), json!({"pid":pid,"source":"win32","code":5})))
        .collect();
    json!({
        "role":role,"peer":peer,"pid":pid,"parent_pid":parent,"binary":image,
        "token":"AppContainer","unlisted_handles":0,"denied":denied,
        "started_ms":start,"exited_ms":exit,"empty_job_ms":empty_job,
        "read_fragment":{"pid":pid,"bytes":crate::LEN,"sha256":fragment.0,"peer_pin":fragment.1,"at_ms":read}
    })
}

fn require(valid: bool, reason: &'static str) -> io::Result<()> {
    valid
        .then_some(())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, reason))
}

fn process_order(
    broker: &VerifiedBroker,
    receivers: &BTreeMap<Role, VerifiedReceiver>,
    cuda: &cuda_evidence::Observation,
) -> io::Result<()> {
    let pids: BTreeSet<_> = [broker.pid, cuda.pid]
        .into_iter()
        .chain(receivers.values().map(|read| read.pid))
        .collect();
    let parent = broker.parent_pid;
    require(
        pids.len() == 5
            && !pids.contains(&parent)
            && parent == cuda.parent_pid
            && receivers.values().all(|read| read.parent_pid == parent),
        "the five isolated processes do not have distinct identities under the same supervisor",
    )?;
    require(
        receivers
            .values()
            .all(|read| read.job_empty_observed_ns <= broker.before_resume_ns)
            && broker.job_empty_observed_ns <= cuda.before_resume_ns,
        "an isolated consumer started before its predecessor's Job was empty",
    )
}

fn find_applied_first_read(broker: &VerifiedBroker, receiver: &VerifiedReceiver) -> bool {
    broker.proof["pages"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|page| {
            page["positions"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|position| {
                    let read = &position["read"];
                    position["role"] == receiver.role.name()
                        && position["object"] == receiver.read_object
                        && read["object"] == receiver.read_object
                        && read["generation"] == receiver.generation
                        && read["run"] == receiver.run
                        && read["binding"] == receiver.tls_binding
                        && read["sequence"] == 0
                        && read["cache_hit"] == false
                })
        })
}

pub fn verify(
    traffic: &Value,
    transcripts: &BTreeMap<Role, Transcript>,
    expected: &IsolationAnchor,
    mut read: impl FnMut(&str, u64) -> io::Result<Vec<u8>>,
) -> io::Result<VerifiedChain> {
    require(
        expected.receivers.keys().copied().eq(PEERS)
            && transcripts.keys().copied().eq(PEERS)
            && expected.broker.selection == Selection::ScoreShortCacheV1
            && expected.cuda.receipt.selection == expected.broker.selection
            && expected.cuda.receipt.generation == expected.broker.generation
            && expected.cuda.receipt.route == expected.broker.route
            && expected.cuda.receipt.reference == SCORE_REFERENCE,
        "isolation anchors must bind one cache qualification and three remote receivers",
    )?;
    // Use the same signed receipt and broker seal consumed by traffic intake.
    let application = &traffic["application"];
    let accepted = check_pinned(
        &application["accepted"],
        32 * 1024,
        &expected.cuda.receipt.receipt_sha256,
    )?;
    let broker_der = check_pinned(
        &application["broker_leaf"],
        1024,
        &expected.broker.certificate_sha256,
    )?;
    let seal = check_pinned(
        &application["page_seal"],
        128 * 1024,
        &expected.broker.page_seal_sha256,
    )?;
    let receipt: Value = serde_json::from_slice(&accepted)?;
    require(
        receipt["page_seal"] == expected.broker.page_seal_sha256,
        "CUDA receipt refers to another broker seal",
    )?;
    let broker = broker_evidence::verify(
        &read("broker-observations.ndjson", 4096)?,
        &broker_der,
        &seal,
        &expected.broker,
    )?;
    let mut verified = BTreeMap::new();
    for role in PEERS {
        let anchor = &expected.receivers[&role];
        require(
            anchor.role == role
                && anchor.generation == broker.generation
                && matches!(&anchor.grant, ReadGrant::Qualification(grant) if grant.role == role),
            "receiver role, cache grant or generation differs from the broker seal",
        )?;
        let name = role.name();
        let receiver = receiver_evidence::verify(
            &read(&format!("{name}-receiver-observations.ndjson"), 16 * 1024)?,
            &read(&format!("{name}-receiver.der"), 1024)?,
            anchor,
        )?;
        require(
            transcripts[&role].binds_receiver(
                &anchor.provider_cert_sha256,
                &receiver.tls_binding,
                anchor.grant.reads(),
            ) && find_applied_first_read(&broker, &receiver),
            "receiver grant or first applied fragment differs from the signed provider transcript",
        )?;
        verified.insert(role, receiver);
    }

    let (_, scored) = anchored_cuda_receipt(&accepted, &expected.cuda.receipt)?;
    let cuda_log = read("CUDA-LAUNCHER-DIAGNOSTICS.log", 512 * 1024)?;
    require(
        hex(&hash(&cuda_log)) == expected.cuda.diagnostics_sha256,
        "CUDA launcher observations differ from their independent digest",
    )?;
    let cuda = cuda_evidence::verify(&cuda_log, &scored, &expected.cuda.launcher)?;
    let first = &scored.rows[0]["fragment_read"]["sha256"];
    require(
        first.as_str() == Some(broker.first_store_read.object.as_str()),
        "CUDA first allowed read differs from the first sealed page fragment",
    )?;
    process_order(&broker, &verified, &cuda)?;
    let cuda_read_object = broker.first_store_read.object.clone();
    Ok(VerifiedChain {
        broker,
        receivers: verified,
        cuda,
        cuda_read_object,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_same_signed_reads_must_be_applied_before_consumers_start() -> io::Result<()> {
        let object = "ab".repeat(32);
        let mut receivers = BTreeMap::new();
        let mut positions = Vec::new();
        for (index, role) in PEERS.into_iter().enumerate() {
            let receiver = VerifiedReceiver {
                observations_sha256: "bc".repeat(32),
                role,
                generation: "7".into(),
                pid: 20 + index as u32,
                parent_pid: 10,
                binary_sha256: "cd".repeat(32),
                run: format!("{index:016x}"),
                tls_binding: format!("{index:064x}"),
                read_object: format!("{:064x}", index + 30),
                read_bytes: 3072,
                before_resume_ns: 110,
                read_started_ns: 120,
                read_finished_ns: 130,
                exit_observed_ns: 140,
                job_empty_observed_ns: 150,
            };
            positions.push(json!({
                "role":role.name(),
                "object":receiver.read_object,
                "read":{
                    "object":receiver.read_object,"sequence":0,"run":receiver.run,
                    "generation":"7","binding":receiver.tls_binding,"cache_hit":false
                }
            }));
            receivers.insert(role, receiver);
        }
        let mut broker = VerifiedBroker {
            observations_sha256: "11".repeat(32),
            page_seal_sha256: "22".repeat(32),
            generation: "7".into(),
            pid: 30,
            parent_pid: 10,
            image_sha256: "cd".repeat(32),
            pages: 3,
            before_resume_ns: 200,
            first_store_read: serde_json::from_value(json!({
                "pid":30,"object":object,"bytes":3072,"started_ns":220,"finished_ns":230,
                "clock":"windows_qpc"
            }))?,
            exit_observed_ns: 240,
            job_empty_observed_ns: 250,
            proof: json!({"pages":[{"positions":positions}]}),
        };
        let mut cuda = cuda_evidence::Observation {
            pid: 40,
            parent_pid: 10,
            image_sha256: "33".repeat(32),
            sid_sha256: "44".repeat(32),
            observed_reads: 3,
            before_resume_ns: 300,
            first_read_ns: 330,
            exited_ns: 440,
            empty_job_ns: 450,
        };
        process_order(&broker, &receivers, &cuda)?;
        for receiver in receivers.values() {
            assert!(find_applied_first_read(&broker, receiver));
        }

        cuda.pid = receivers[&Role::S21].pid;
        assert!(process_order(&broker, &receivers, &cuda).is_err());
        cuda.pid = 40;
        cuda.parent_pid = 11;
        assert!(process_order(&broker, &receivers, &cuda).is_err());
        cuda.parent_pid = 10;
        cuda.before_resume_ns = broker.job_empty_observed_ns - 1;
        assert!(process_order(&broker, &receivers, &cuda).is_err());
        cuda.before_resume_ns = 300;
        broker.before_resume_ns = receivers[&Role::Mac].job_empty_observed_ns - 1;
        assert!(process_order(&broker, &receivers, &cuda).is_err());

        let receiver = &receivers[&Role::Mac];
        let read = broker.proof["pages"][0]["positions"][1]["read"].clone();
        for (field, wrong) in [
            ("generation", json!("6")),
            ("sequence", json!(1)),
            ("binding", json!(receivers[&Role::S21].tls_binding)),
            ("object", json!(receivers[&Role::S21].read_object)),
            ("cache_hit", json!(true)),
        ] {
            let changed = &mut broker.proof["pages"][0]["positions"][1]["read"];
            *changed = read.clone();
            changed[field] = wrong;
            assert!(!find_applied_first_read(&broker, receiver), "{field}");
        }
        Ok(())
    }
}
