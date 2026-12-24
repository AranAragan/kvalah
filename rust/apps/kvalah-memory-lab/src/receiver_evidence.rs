//! Replay original observations from one protected Windows fragment receiver.
use crate::{
    LEN, ReadGrant, bad, check, hash, hex, parse_id, planned_wire_window,
    short_pages::{PROTOCOL, Role, StoreReadObservation},
};
use ring::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use x509_parser::prelude::{FromDer, X509Certificate};

const READ_WITNESS: &[u8] = b"Kvalah-MT01-fragment-read/v1\0";
pub const RECEIVER_MEMORY_LIMIT_BYTES: usize = 256 << 20;
pub(crate) const DENIAL_CONTROLS: [&str; 4] = [
    "full_source",
    "alternate_path",
    "unrelated_file",
    "wrong_fragment",
];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FragmentRead {
    pub pid: u32,
    pub run: String,
    pub object: String,
    pub generation: String,
    pub protocol: String,
    pub peer: String,
    pub binding: String,
    pub bytes: usize,
    pub rx: u64,
    pub tx: u64,
    pub denials: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objects: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) first_store_read: Option<StoreReadObservation>,
}

impl FragmentRead {
    pub fn first_store_read(&self) -> Option<&StoreReadObservation> {
        self.first_store_read.as_ref()
    }

    pub fn verify_first_store_read(&self, object: &str) -> io::Result<()> {
        self.first_store_read
            .as_ref()
            .ok_or_else(bad)?
            .verify(self.pid, object)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FragmentReadWitness {
    pub(crate) fragment_read: FragmentRead,
    pub(crate) signature: Vec<u8>,
}

pub(crate) fn witness_message(report: &FragmentRead) -> io::Result<Vec<u8>> {
    let mut message = READ_WITNESS.to_vec();
    message.extend(serde_json::to_vec(report)?);
    Ok(message)
}

/// Historical witness bytes retain their original domain and optional fields.
pub fn verify_fragment_read(cert: &[u8], record: &[u8]) -> io::Result<FragmentRead> {
    check(cert.len() <= 1024 && record.len() <= 8192)?;
    let witness: FragmentReadWitness = serde_json::from_slice(record)?;
    let (rest, cert) = X509Certificate::from_der(cert).map_err(|_| bad())?;
    check(rest.is_empty() && witness.signature.len() <= 72)?;
    let public = cert.public_key().subject_public_key.data.as_ref();
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, public)
        .verify(
            &witness_message(&witness.fragment_read)?,
            &witness.signature,
        )
        .map_err(|_| bad())?;
    Ok(witness.fragment_read)
}

/// Authenticate the historical receipt while keeping release and isolation
/// decisions separate from signature validity.
pub fn verify_pinned_fragment_read(
    cert: &[u8],
    record: &[u8],
    certificate_pin: &str,
) -> io::Result<FragmentRead> {
    require(
        cert.len() <= 1024 && hex(&hash(cert)) == certificate_pin,
        "historical receiver certificate differs from its pin",
    )?;
    verify_fragment_read(cert, record)
}

/// Obtain these anchors independently of the four records being reviewed.
#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiverAnchor {
    pub role: Role,
    pub generation: String,
    pub parent_pid: u32,
    pub max_cpu_pct: u8,
    pub binary_sha256: String,
    pub appcontainer_sid_sha256: String,
    pub receiver_cert_sha256: String,
    pub provider_cert_sha256: String,
    pub observations_sha256: String,
    pub grant: ReadGrant,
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
    run: String,
    native_receiver_host: bool,
    before_resume_ns: u64,
    denial_controls_present: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    fragment_receiver_ready: bool,
    pid: u32,
    run: String,
    identity: String,
    denials: Vec<Value>,
    generation: String,
    ready_qpc_ns: u64,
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
    run: String,
    native_receiver_host: bool,
    exit_observed_ns: u64,
    job_empty_observed_ns: u64,
}

#[derive(Serialize)]
pub struct VerifiedReceiver {
    pub observations_sha256: String,
    pub role: Role,
    pub generation: String,
    pub pid: u32,
    pub parent_pid: u32,
    pub binary_sha256: String,
    pub run: String,
    pub tls_binding: String,
    pub read_object: String,
    pub read_bytes: usize,
    pub read_started_ns: u64,
    pub read_finished_ns: u64,
    pub exit_observed_ns: u64,
    pub job_empty_observed_ns: u64,
    #[serde(skip)]
    pub(crate) before_resume_ns: u64,
}

fn require(valid: bool, reason: &'static str) -> io::Result<()> {
    valid
        .then_some(())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, reason))
}

pub(crate) fn decimal_id(value: &str) -> bool {
    value
        .parse::<u64>()
        .is_ok_and(|n| n > 0 && n.to_string() == value)
}

pub(crate) fn access_denials_match(denials: &[Value]) -> bool {
    denials.len() == DENIAL_CONTROLS.len()
        && denials
            .iter()
            .zip(DENIAL_CONTROLS)
            .all(|(row, role)| row["role"] == role && row["source"] == "win32" && row["code"] == 5)
}

/// Verifies one receiver. Page application and campaign acceptance require
/// their own primary evidence in addition to this result.
pub fn verify(
    observations: &[u8],
    certificate: &[u8],
    expected: &ReceiverAnchor,
) -> io::Result<VerifiedReceiver> {
    require(
        !observations.is_empty()
            && observations.len() <= 16 * 1024
            && certificate.len() <= 1024
            && hex(&hash(observations)) == expected.observations_sha256
            && hex(&hash(certificate)) == expected.receiver_cert_sha256,
        "receiver records or certificate differ from independent anchors",
    )?;
    for pin in [
        &expected.binary_sha256,
        &expected.appcontainer_sid_sha256,
        &expected.provider_cert_sha256,
    ] {
        parse_id(pin)?;
    }
    expected.grant.validate()?;
    require(
        expected.role != Role::Msi
            && expected
                .grant
                .planned_role()
                .is_none_or(|role| role == expected.role)
            && decimal_id(&expected.generation)
            && expected.parent_pid != 0
            && (1..=25).contains(&expected.max_cpu_pct)
            && expected.receiver_cert_sha256 != expected.provider_cert_sha256,
        "receiver anchors do not identify an authorized remote read",
    )?;
    let text = std::str::from_utf8(observations).map_err(io::Error::other)?;
    let mut records = text.lines();
    let (Some(start), Some(ready), Some(read), Some(exit), None) = (
        records.next(),
        records.next(),
        records.next(),
        records.next(),
        records.next(),
    ) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected four original receiver records",
        ));
    };
    // The supervisor emits its record after resuming the process. The child's
    // readiness line can reach the shared diagnostics pipe first. QPC, not
    // the order of those two writes, proves the causal order.
    let (start, ready): (Launch, Ready) = match serde_json::from_str(start) {
        Ok(launch) => (launch, serde_json::from_str(ready)?),
        Err(_) => (serde_json::from_str(ready)?, serde_json::from_str(start)?),
    };
    let exit: Terminal = serde_json::from_str(exit)?;
    let run = expected.grant.run();
    require(
        start.appcontainer_launch
            && decimal_id(&start.creation_ticks)
            && start.pid > 0
            && start.parent == expected.parent_pid
            && start.pid != start.parent
            && start.binary_sha256 == expected.binary_sha256
            && start.appcontainer_sid_sha256 == expected.appcontainer_sid_sha256
            && start.capabilities == 0
            && start.handles == 3
            && start.job_member_count == 1
            && (1..=expected.max_cpu_pct).contains(&start.cpu_pct)
            && start.memory_limit_bytes == RECEIVER_MEMORY_LIMIT_BYTES
            && start.action == "pull-isolated-fragment"
            && start.no_child_process_creation
            && start.detached
            && start.native_receiver_host
            && start.denial_controls_present
            && start.run == run
            && start.generation == expected.generation,
        "receiver launch differs from the pinned AppContainer, parent, image or grants",
    )?;
    let witness = verify_fragment_read(certificate, read.as_bytes())?;
    let reads = expected.grant.reads();
    let first = reads.first().ok_or_else(bad)?;
    let reserve = planned_wire_window(u32::try_from(reads.len() + 1).map_err(io::Error::other)?)?;
    parse_id(&witness.binding)?;
    require(
        witness.pid == start.pid
            && witness.run == run
            && witness.object == expected.grant.subject()?
            && witness.generation == expected.generation
            && witness.protocol == PROTOCOL
            && witness.peer == expected.provider_cert_sha256
            && witness.bytes == reads.len() * LEN
            && witness.rx > 0
            && witness.tx > 0
            && witness
                .rx
                .checked_add(witness.tx)
                .is_some_and(|bytes| bytes <= reserve)
            && match &expected.grant {
                ReadGrant::Short(_) => witness.objects.as_deref() == Some(reads),
                _ => witness.objects.is_none(),
            },
        "signed receiver witness differs from the authorized role, generation, first read or wire limit",
    )?;
    require(
        ready.fragment_receiver_ready
            && ready.pid == start.pid
            && ready.run == run
            && ready.generation == expected.generation
            && ready.identity == expected.receiver_cert_sha256
            && ready.denials == witness.denials
            && access_denials_match(&witness.denials),
        "receiver readiness or one of its four verified access denials is missing",
    )?;
    require(
        exit.appcontainer_terminal
            && exit.pid == start.pid
            && exit.run == run
            && exit.generation == expected.generation
            && exit.exit == 0
            && exit.native_receiver_host
            && exit.job_member_count == 1
            && exit.job_active == 0
            && exit.job_drained,
        "receiver terminal or empty Job observation differs",
    )?;
    witness.verify_first_store_read(first)?;
    let read = witness.first_store_read.ok_or_else(bad)?;
    require(
        start.before_resume_ns <= ready.ready_qpc_ns && ready.ready_qpc_ns <= read.started_ns,
        "receiver became ready outside its protected startup and reading interval",
    )?;
    read.verify_qpc_lifetime(
        start.before_resume_ns,
        exit.exit_observed_ns,
        exit.job_empty_observed_ns,
    )?;
    Ok(VerifiedReceiver {
        observations_sha256: expected.observations_sha256.clone(),
        role: expected.role,
        generation: witness.generation,
        pid: witness.pid,
        parent_pid: start.parent,
        binary_sha256: start.binary_sha256,
        run: witness.run,
        tls_binding: witness.binding,
        read_object: read.object,
        read_bytes: read.bytes,
        read_started_ns: read.started_ns,
        read_finished_ns: read.finished_ns,
        exit_observed_ns: exit.exit_observed_ns,
        job_empty_observed_ns: exit.job_empty_observed_ns,
        before_resume_ns: start.before_resume_ns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ReadSequence, identity::certificate};
    use ring::{
        rand::SystemRandom,
        signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
    };
    use serde_json::json;

    fn journal(records: &[Value]) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for record in records {
            serde_json::to_writer(&mut bytes, record)?;
            bytes.push(b'\n');
        }
        Ok(bytes)
    }

    #[test]
    fn original_receiver_records_need_one_coherent_protected_lifetime() -> io::Result<()> {
        let rng = SystemRandom::new();
        let algorithm = &ECDSA_P256_SHA256_ASN1_SIGNING;
        let key = EcdsaKeyPair::generate_pkcs8(algorithm, &rng).map_err(|_| bad())?;
        let signer = EcdsaKeyPair::from_pkcs8(algorithm, key.as_ref(), &rng).map_err(|_| bad())?;
        let leaf = certificate(&signer)?;
        let mut anchors = ReceiverAnchor {
            role: Role::Rog,
            generation: "7".into(),
            parent_pid: 18,
            max_cpu_pct: 20,
            binary_sha256: "aa".repeat(32),
            appcontainer_sid_sha256: "bb".repeat(32),
            receiver_cert_sha256: hex(&hash(&leaf)),
            provider_cert_sha256: "cc".repeat(32),
            observations_sha256: String::new(),
            grant: ReadGrant::Short(ReadSequence {
                run: "0123456789abcdef".into(),
                reads: vec![hex(&hash(&[0; LEN]))],
            }),
        };
        let run = anchors.grant.run();
        let denials = DENIAL_CONTROLS.map(|role| json!({"role":role,"source":"win32","code":5}));
        let launch = json!({
            "appcontainer_launch":true,"pid":19,"parent":18,"creation_ticks":"100000",
            "binary_sha256":anchors.binary_sha256,"appcontainer_sid_sha256":anchors.appcontainer_sid_sha256,
            "capabilities":0,"handles":3,"cpu_pct":20,"job_member_count":1,
            "memory_limit_bytes":RECEIVER_MEMORY_LIMIT_BYTES,"action":"pull-isolated-fragment",
            "no_child_process_creation":true,"detached":true,"generation":"7","run":run,
            "native_receiver_host":true,"before_resume_ns":100,"denial_controls_present":true
        });
        let ready = json!({
            "fragment_receiver_ready":true,"pid":19,"run":run,"identity":anchors.receiver_cert_sha256,
            "denials":denials,"generation":"7","ready_qpc_ns":110
        });
        let terminal = json!({
            "appcontainer_terminal":true,"pid":19,"exit":0,"job_member_count":1,"job_active":0,
            "job_drained":true,"job_rechecks":0,"generation":"7","run":run,"native_receiver_host":true,
            "exit_observed_ns":160,"job_empty_observed_ns":170
        });
        let witness = json!({
            "pid":19,"run":run,"object":anchors.grant.subject()?,"generation":"7","protocol":PROTOCOL,
            "peer":anchors.provider_cert_sha256,"binding":"dd".repeat(32),"bytes":LEN,
            "rx":5000,"tx":1024,"denials":denials,"objects":anchors.grant.reads(),
            "first_store_read":{"pid":19,"object":anchors.grant.reads()[0],"bytes":LEN,
                "started_ns":130,"finished_ns":140,"clock":"windows_qpc"}
        });
        let sign = |witness: Value| -> io::Result<Value> {
            let fragment_read: FragmentRead = serde_json::from_value(witness)?;
            let signature = signer
                .sign(&rng, &witness_message(&fragment_read)?)
                .map_err(|_| bad())?;
            Ok(serde_json::to_value(FragmentReadWitness {
                fragment_read,
                signature: signature.as_ref().to_vec(),
            })?)
        };
        let records = [launch, ready, sign(witness.clone())?, terminal];
        let raw = journal(&records)?;
        anchors.observations_sha256 = hex(&hash(&raw));
        let expected_receipt = verify(&raw, &leaf, &anchors)?;
        assert_eq!(
            (
                expected_receipt.pid,
                expected_receipt.read_bytes,
                expected_receipt.read_finished_ns
            ),
            (19, 3072, 140)
        );
        assert!(verify(&raw[..raw.len() - 1], &leaf, &anchors).is_err());
        let mut ready_written_first = records.clone();
        ready_written_first.swap(0, 1);
        let read = journal(&ready_written_first)?;
        anchors.observations_sha256 = hex(&hash(&read));
        verify(&read, &leaf, &anchors)?;

        for (index, field, value) in [
            (0, "handles", json!(4)),
            (0, "cpu_pct", json!(21)),
            (0, "binary_sha256", json!("11".repeat(32))),
            (0, "denial_controls_present", json!(false)),
            (1, "ready_qpc_ns", json!(99)),
            (1, "denials", json!([])),
            (3, "generation", json!("6")),
            (3, "job_active", json!(1)),
            (3, "exit_observed_ns", json!(139)),
            (3, "job_empty_observed_ns", json!(159)),
        ] {
            let mut changed = records.clone();
            changed[index][field] = value;
            let raw = journal(&changed)?;
            anchors.observations_sha256 = hex(&hash(&raw));
            assert!(verify(&raw, &leaf, &anchors).is_err(), "{field}");
        }
        let mut legacy = witness.clone();
        legacy["first_store_read"]
            .as_object_mut()
            .ok_or_else(bad)?
            .remove("clock");
        let legacy = sign(legacy)?;
        verify_fragment_read(&leaf, &serde_json::to_vec(&legacy)?)?;
        for changed_witness in [
            legacy,
            {
                let mut wrong_pid = witness.clone();
                wrong_pid["first_store_read"]["pid"] = json!(20);
                sign(wrong_pid)?
            },
            {
                let mut wrong_fragment = witness.clone();
                wrong_fragment["first_store_read"]["object"] = json!("12".repeat(32));
                sign(wrong_fragment)?
            },
            {
                let mut wrong_run = witness;
                wrong_run["run"] = json!("0123456789abcdee");
                sign(wrong_run)?
            },
        ] {
            let mut changed = records.clone();
            changed[2] = changed_witness;
            let raw = journal(&changed)?;
            anchors.observations_sha256 = hex(&hash(&raw));
            assert!(verify(&raw, &leaf, &anchors).is_err());
        }
        let mut reordered = records.clone();
        reordered.swap(2, 3);
        let raw = journal(&reordered)?;
        anchors.observations_sha256 = hex(&hash(&raw));
        assert!(verify(&raw, &leaf, &anchors).is_err());
        let key = EcdsaKeyPair::generate_pkcs8(algorithm, &rng).map_err(|_| bad())?;
        let signer = EcdsaKeyPair::from_pkcs8(algorithm, key.as_ref(), &rng).map_err(|_| bad())?;
        let other_leaf = certificate(&signer)?;
        assert!(verify_fragment_read(&other_leaf, &serde_json::to_vec(&records[2])?).is_err());
        Ok(())
    }
}
