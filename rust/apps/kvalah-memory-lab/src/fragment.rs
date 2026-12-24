//! Locally authorized read-only transfers on the existing MT01 wire protocol.
use super::{Hash, LEN, check, hash, hex, parse_id};
use crate::{
    campaign::{self, Cache},
    short_pages::Role,
    ui_qualification,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Successive observations of the first protected G response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponsePhase {
    AwaitingHead,
    Head(u64),
    Body(u64),
    Finished,
}

impl ResponsePhase {
    pub fn advance(previous: Option<Self>, event: &str, bytes: u64) -> std::io::Result<Self> {
        use ResponsePhase::{AwaitingHead, Body, Finished, Head};
        let body_bytes = LEN as u64;
        match (previous, event) {
            (None, "authenticated_request_flushed") if bytes == 0 => Ok(AwaitingHead),
            (Some(AwaitingHead), "reply_head_read") if (1..=2).contains(&bytes) => Ok(Head(bytes)),
            (Some(AwaitingHead), "reply_head_interrupted") if bytes == 0 => Ok(Finished),
            (Some(Head(first)), "reply_head_interrupted") if (first..2).contains(&bytes) => {
                Ok(Finished)
            }
            (Some(Head(_)), "first_body_read") if (1..=body_bytes).contains(&bytes) => {
                Ok(Body(bytes))
            }
            (Some(Head(_)), "reply_body_interrupted") if bytes == 0 => Ok(Finished),
            (Some(Body(first)), "reply_body_interrupted")
                if (first..body_bytes).contains(&bytes) =>
            {
                Ok(Finished)
            }
            (Some(Body(_)), "reply_frame_complete") if bytes == body_bytes => Ok(Finished),
            _ => Err(std::io::Error::other(
                "unexpected fragment response phase or byte boundary",
            )),
        }
    }
}

#[cfg(test)]
#[test]
fn response_phase_distinguishes_zero_partial_and_complete_reads() -> std::io::Result<()> {
    use ResponsePhase::{AwaitingHead, Body, Finished, Head};
    assert_eq!(
        ResponsePhase::advance(None, "authenticated_request_flushed", 0)?,
        AwaitingHead
    );
    assert_eq!(
        ResponsePhase::advance(Some(AwaitingHead), "reply_head_interrupted", 0)?,
        Finished
    );
    assert_eq!(
        ResponsePhase::advance(Some(AwaitingHead), "reply_head_read", 1)?,
        Head(1)
    );
    assert_eq!(
        ResponsePhase::advance(Some(Head(1)), "reply_head_interrupted", 1)?,
        Finished
    );
    assert!(ResponsePhase::advance(Some(Head(2)), "reply_head_interrupted", 2).is_err());
    assert_eq!(
        ResponsePhase::advance(Some(Head(2)), "first_body_read", 512)?,
        Body(512)
    );
    assert_eq!(
        ResponsePhase::advance(Some(Body(512)), "reply_body_interrupted", 768)?,
        Finished
    );
    assert!(ResponsePhase::advance(Some(Body(512)), "reply_body_interrupted", 511).is_err());
    assert!(
        ResponsePhase::advance(Some(Body(LEN as u64)), "reply_body_interrupted", LEN as u64)
            .is_err()
    );
    assert!(ResponsePhase::advance(Some(Head(2)), "reply_frame_complete", LEN as u64).is_err());
    assert_eq!(
        ResponsePhase::advance(Some(Body(512)), "reply_frame_complete", LEN as u64)?,
        Finished
    );
    assert!(ResponsePhase::advance(Some(Finished), "first_body_read", 512).is_err());
    Ok(())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SingleFragment {
    pub run: String,
    pub object: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReadSequence {
    pub run: String,
    pub reads: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignReads {
    pub run: String,
    pub role: Role,
    pub cache: Cache,
    pub reads: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QualificationReads {
    pub run: String,
    pub role: Role,
    pub cache_qualification: u8,
    pub reads: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UiQualificationReads {
    pub run: String,
    pub role: Role,
    pub ui_qualification: String,
    pub reads: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ReadGrant {
    Single(SingleFragment),
    Short(ReadSequence),
    Campaign(CampaignReads),
    Qualification(QualificationReads),
    UiQualification(UiQualificationReads),
}

impl ReadGrant {
    pub fn run(&self) -> &str {
        match self {
            Self::Single(grant) => &grant.run,
            Self::Short(grant) => &grant.run,
            Self::Campaign(grant) => &grant.run,
            Self::Qualification(grant) => &grant.run,
            Self::UiQualification(grant) => &grant.run,
        }
    }

    pub fn reads(&self) -> &[String] {
        match self {
            Self::Single(grant) => std::slice::from_ref(&grant.object),
            Self::Short(grant) => &grant.reads,
            Self::Campaign(grant) => &grant.reads,
            Self::Qualification(grant) => &grant.reads,
            Self::UiQualification(grant) => &grant.reads,
        }
    }

    pub fn validate(&self) -> std::io::Result<()> {
        check(self.run().len() == 16 && self.run().bytes().all(|b| b.is_ascii_hexdigit()))?;
        match self {
            Self::Campaign(grant) => campaign::check_reads(grant.role, grant.cache, &grant.reads)?,
            Self::Qualification(grant) => {
                check(
                    grant.cache_qualification == 1
                        && self.run().bytes().all(|b| !b.is_ascii_uppercase())
                        && self.run() != "0000000000000000",
                )?;
                campaign::check_qualification_reads(grant.role, &grant.reads)?;
            }
            Self::UiQualification(grant) => {
                check(
                    grant.role != Role::Msi
                        && grant.ui_qualification == ui_qualification::REGISTERED_ADDENDUM
                        && self.run().bytes().all(|b| !b.is_ascii_uppercase())
                        && self.run() != "0000000000000000",
                )?;
                ui_qualification::verify_read_order(grant.role, &grant.reads)?;
            }
            _ => check((1..=15).contains(&self.reads().len()))?,
        }
        for object in self.reads() {
            check(hex(&parse_id(object)?) == *object)?;
        }
        Ok(())
    }

    pub fn unique(&self) -> BTreeSet<&String> {
        self.reads().iter().collect()
    }

    pub fn subject(&self) -> std::io::Result<String> {
        match self {
            Self::Single(grant) => Ok(grant.object.clone()),
            _ => Ok(hex(&hash(&serde_json::to_vec(self)?))),
        }
    }

    pub fn planned_role(&self) -> Option<Role> {
        match self {
            Self::Campaign(grant) => Some(grant.role),
            Self::Qualification(grant) => Some(grant.role),
            Self::UiQualification(grant) => Some(grant.role),
            _ => None,
        }
    }

    pub(super) fn permits(&self, sequence: u32, op: u8, id: Hash) -> std::io::Result<()> {
        let index = sequence as usize;
        match self.reads().get(index) {
            Some(expected) => check(op == b'G' && id == parse_id(expected)?),
            None => check(index == self.reads().len() && op == b'X' && id == [0; 32]),
        }
    }
}

// Only the frozen S21 misses of rows 1, 2 and 3 in the cold placement.
// This is a one-connection G...G,X permit, never the general upload endpoint.
#[cfg(any(target_os = "android", test))]
pub(super) fn phone_short_grant(raw: &[u8], limit: u64) -> std::io::Result<ReadGrant> {
    const PIN: &str = "d4ccd6c772b548c48374f1c97d0283c33a3e3cf03131de486fb6d3708d6b82a4";
    check(limit == super::planned_wire_window(16)?)?;
    let grant: ReadSequence = serde_json::from_slice(raw)?;
    check(grant.reads.len() == 15 && hash(&serde_json::to_vec(&grant.reads)?) == parse_id(PIN)?)?;
    let plan = ReadGrant::Short(grant);
    plan.validate()?;
    Ok(plan)
}

#[cfg(any(target_os = "android", test))]
pub(super) fn phone_cache_qualification(raw: &[u8], limit: u64) -> std::io::Result<ReadGrant> {
    check(limit == super::planned_wire_window(campaign::S21_CACHE_QUALIFICATION_READS + 1)?)?;
    let grant: QualificationReads = serde_json::from_slice(raw)?;
    check(grant.role == Role::S21)?;
    let plan = ReadGrant::Qualification(grant);
    plan.validate()?;
    Ok(plan)
}

#[cfg(any(target_os = "android", test))]
pub(super) fn phone_ui_qualification(plan: &ReadGrant, limit: u64) -> std::io::Result<()> {
    check(matches!(plan, ReadGrant::UiQualification(grant) if grant.role == Role::S21))?;
    plan.validate()?;
    check(limit == ui_qualification::provider_wire_bound(Role::S21)?)
}

#[cfg(test)]
pub(crate) fn check_closed_ui_read_grants(staged: &std::path::Path) -> std::io::Result<()> {
    for role in [Role::Rog, Role::Mac, Role::S21] {
        let raw = std::fs::read(staged.join(format!("{}-reads.json", role.name())))?;
        let declaration = UiQualificationReads {
            run: "0123456789abcdef".into(),
            role,
            ui_qualification: ui_qualification::REGISTERED_ADDENDUM.into(),
            reads: serde_json::from_slice(&raw)?,
        };
        let grant = ReadGrant::UiQualification(declaration.clone());
        grant.validate()?;
        let serialized = serde_json::to_vec(&grant)?;
        let received: ReadGrant = serde_json::from_slice(&serialized)?;
        assert_eq!(received, grant);
        assert_eq!(received.subject()?, grant.subject()?);
        let reads = grant.reads();
        let commands = u32::try_from(reads.len()).map_err(std::io::Error::other)?;
        assert!(grant.permits(0, b'G', parse_id(&reads[0])?).is_ok());
        assert!(grant.permits(0, b'P', parse_id(&reads[0])?).is_err());
        assert!(grant.permits(commands - 1, b'X', [0; 32]).is_err());
        assert!(grant.permits(commands, b'X', [0; 32]).is_ok());
        assert!(grant.permits(commands + 1, b'X', [0; 32]).is_err());
        let window = super::planned_wire_window(commands + 1)?;
        assert!(phone_short_grant(&serialized, super::planned_wire_window(16)?).is_err());
        assert!(
            phone_cache_qualification(
                &serialized,
                super::planned_wire_window(campaign::S21_CACHE_QUALIFICATION_READS + 1)?,
            )
            .is_err()
        );
        if role == Role::S21 {
            assert_eq!(window, 1_754_112);
            phone_ui_qualification(&received, window)?;
            assert!(phone_ui_qualification(&received, window + 1).is_err());
        } else {
            assert!(phone_ui_qualification(&received, window).is_err());
        }
        let mut changed = declaration.clone();
        changed.reads.swap(0, 1);
        assert!(ReadGrant::UiQualification(changed).validate().is_err());
        for changed in [
            UiQualificationReads {
                role: Role::Msi,
                ..declaration.clone()
            },
            UiQualificationReads {
                ui_qualification: "0".repeat(64),
                ..declaration.clone()
            },
            UiQualificationReads {
                run: "0000000000000000".into(),
                ..declaration.clone()
            },
        ] {
            assert!(ReadGrant::UiQualification(changed).validate().is_err());
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn qualification_phone_grant_requires_the_pinned_misses_and_separate_wire_window() {
    let Some(input) = std::env::var_os("KVALAH_MT013_S21_COLD_ASSET") else {
        return;
    };
    let cold: Vec<String> = serde_json::from_slice(&std::fs::read(input).unwrap()).unwrap();
    campaign::check_reads(Role::S21, Cache::Cold, &cold).unwrap();
    let mut unique = BTreeSet::new();
    let mut grant = QualificationReads {
        run: "0123456789abcdef".into(),
        role: Role::S21,
        cache_qualification: 1,
        reads: cold[..15]
            .iter()
            .filter(|id| unique.insert(*id))
            .cloned()
            .collect(),
    };
    let limit = super::planned_wire_window(13).unwrap();
    let raw = serde_json::to_vec(&grant).unwrap();
    let permit = phone_cache_qualification(&raw, limit).unwrap();
    assert_eq!(permit.reads().len(), 12);
    assert!(phone_short_grant(&raw, super::planned_wire_window(16).unwrap()).is_err());
    assert!(phone_cache_qualification(&raw, limit + 1).is_err());
    assert!(permit.permits(12, b'X', [0; 32]).is_ok());
    assert!(permit.permits(13, b'X', [0; 32]).is_err());
    assert!(permit.permits(11, b'X', [0; 32]).is_err());
    assert!(
        permit
            .permits(0, b'P', parse_id(&grant.reads[0]).unwrap())
            .is_err()
    );
    for modification in [
        {
            let mut g = grant.clone();
            g.role = Role::Mac;
            g
        },
        {
            let mut g = grant.clone();
            g.cache_qualification = 0;
            g
        },
        {
            let mut g = grant.clone();
            g.run = "0000000000000000".into();
            g
        },
        {
            let mut g = grant.clone();
            g.reads.push(cold[0].clone());
            g
        },
    ] {
        assert!(
            phone_cache_qualification(&serde_json::to_vec(&modification).unwrap(), limit).is_err()
        );
    }
    grant.reads.swap(0, 1);
    assert!(phone_cache_qualification(&serde_json::to_vec(&grant).unwrap(), limit).is_err());
}

#[cfg(test)]
#[test]
fn usb_short_rejects_a_different_plan_or_reservation() {
    let example = serde_json::to_vec(&ReadSequence {
        run: "0123456789abcdef".into(),
        reads: vec!["a".repeat(64); 15],
    })
    .unwrap();
    let maximum = super::planned_wire_window(16).unwrap();
    assert!(phone_short_grant(&example, maximum).is_err());
    assert!(phone_short_grant(&example, maximum + 1).is_err());
    if let Some(input) = std::env::var_os("KVALAH_MT013_S21_COLD_ASSET") {
        let rows: Vec<String> = serde_json::from_slice(&std::fs::read(input).unwrap()).unwrap();
        campaign::check_reads(Role::S21, Cache::Cold, &rows).unwrap();
        let mut sequence = ReadSequence {
            run: "fedcba9876543210".into(),
            reads: rows[..15].to_vec(),
        };
        let raw = serde_json::to_vec(&sequence).unwrap();
        let permit = phone_short_grant(&raw, maximum).unwrap();
        assert!(phone_short_grant(&raw, maximum - 1).is_err());
        for (index, key) in sequence.reads.iter().enumerate() {
            let id = parse_id(key).unwrap();
            let seq = u32::try_from(index).unwrap();
            assert!(permit.permits(seq, b'G', id).is_ok());
            assert!(permit.permits(seq, b'P', id).is_err());
            assert!(permit.permits(seq, b'X', [0; 32]).is_err());
        }
        assert!(permit.permits(15, b'X', [0; 32]).is_ok());
        assert!(permit.permits(15, b'G', [0; 32]).is_err());
        sequence.reads.reverse();
        assert!(phone_short_grant(&serde_json::to_vec(&sequence).unwrap(), maximum).is_err());
    }
}

#[cfg(windows)]
pub use receiver::FragmentReceiver;

#[cfg(windows)]
pub(super) use receiver::receive_isolated;

#[cfg(windows)]
mod receiver {
    use super::*;
    use crate::{
        FragmentObservation, Identity, LEN, Pair, StorageAction, StorageLink, Store, WireQuota,
        bad, client, deny_files, planned_wire_window, read_limited,
        receiver_evidence::{FragmentRead, FragmentReadWitness, witness_message},
        short_pages::StoreReadObservation,
    };
    use ring::rand::SystemRandom;
    use serde_json::json;
    use std::{
        fs,
        io::{self, Read, Write},
        net::SocketAddrV4,
        path::{Path, PathBuf},
        sync::mpsc,
        time::Instant,
    };

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct FragmentReceiver {
        pub target: SocketAddrV4,
        pub peer: String,
        pub identity: String,
        pub protocol: String,
        pub generation: String,
        pub fragment: ReadGrant,
        pub denied: [String; 4],
    }

    #[cfg(test)]
    #[test]
    #[ignore = "private frozen archive for software-only Windows broker replay"]
    fn prepare_offline_broker_witnesses() -> io::Result<()> {
        use crate::{identity::certificate, short_broker::BrokerRequest, verify_fragment_read};
        use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};

        let archived =
            PathBuf::from(std::env::var_os("MT013_OFFLINE_BROKER_INPUTS").ok_or_else(bad)?);
        let staged =
            PathBuf::from(std::env::var_os("MT013_OFFLINE_BROKER_FIXTURE").ok_or_else(bad)?);
        let mut request: BrokerRequest =
            serde_json::from_slice(&fs::read(archived.join("valid-request.json"))?)?;
        let rejected: BrokerRequest =
            serde_json::from_slice(&fs::read(archived.join("invalid-request.json"))?)?;
        let fixture_generation = "18446744073709551600";
        check(request.generation != fixture_generation)?;
        request.generation = fixture_generation.into();
        fs::create_dir(&staged)?;
        fs::create_dir(staged.join("inputs"))?;
        fs::create_dir(staged.join("handoff"))?;
        for input in ["rows.json", "bank.json"] {
            fs::copy(
                archived.join("inputs").join(input),
                staged.join("inputs").join(input),
            )?;
        }

        let rng = SystemRandom::new();
        for role in [Role::Msi, Role::Rog, Role::Mac] {
            let source = archived.join("handoff").join(role.name());
            let dest = staged.join("handoff").join(role.name());
            fs::create_dir(&dest)?;
            for object in fs::read_dir(&source)? {
                let object = object?;
                let name = object.file_name();
                if name != "receiver.der" {
                    parse_id(name.to_str().ok_or_else(bad)?)?;
                    fs::copy(object.path(), dest.join(name))?;
                }
            }
            if role == Role::Msi {
                continue;
            }
            let peer = request.peers.get_mut(&role).ok_or_else(bad)?;
            let witness = peer
                .transcript
                .iter_mut()
                .find(|event| event.get("fragment_read").is_some())
                .ok_or_else(bad)?;
            let prior = fs::read(source.join("receiver.der"))?;
            check(hex(&hash(&prior)) == peer.receiver)?;
            let mut report = verify_fragment_read(&prior, &serde_json::to_vec(witness)?)?;
            check(report.first_store_read().is_none())?;
            let object = report
                .objects
                .as_ref()
                .and_then(|list| list.first())
                .ok_or_else(bad)?;
            let (_, observation) = StoreReadObservation::measure(object, || {
                read_limited(&dest.join(object), LEN as u64)
            })?;
            report.first_store_read = Some(observation);
            report.pid = std::process::id();
            report.generation = fixture_generation.into();

            // An in-memory fixture key can sign only this test report. The
            // original provider certificates and signed G/X acknowledgements stay intact.
            let algorithm = &ECDSA_P256_SHA256_ASN1_SIGNING;
            let key = EcdsaKeyPair::generate_pkcs8(algorithm, &rng).map_err(|_| bad())?;
            let signer =
                EcdsaKeyPair::from_pkcs8(algorithm, key.as_ref(), &rng).map_err(|_| bad())?;
            let leaf = certificate(&signer)?;
            let signature = signer
                .sign(&rng, &witness_message(&report)?)
                .map_err(|_| bad())?;
            *witness = serde_json::to_value(FragmentReadWitness {
                fragment_read: report,
                signature: signature.as_ref().to_vec(),
            })?;
            peer.receiver = hex(&hash(&leaf));
            peer.generation = fixture_generation.into();
            fs::write(dest.join("receiver.der"), leaf)?;
        }
        let valid = serde_json::to_vec(&request)?;
        let negative_g = rejected.peers[&Role::Rog]
            .transcript
            .iter()
            .find(|record| record["op"] == "G")
            .and_then(|record| record.get("signature"))
            .ok_or_else(bad)?;
        let first = request
            .peers
            .get_mut(&Role::Rog)
            .ok_or_else(bad)?
            .transcript
            .iter_mut()
            .find(|record| record["op"] == "G")
            .ok_or_else(bad)?;
        first["signature"] = negative_g.clone();
        fs::write(staged.join("valid-request.json"), valid)?;
        fs::write(
            staged.join("invalid-request.json"),
            serde_json::to_vec(&request)?,
        )?;
        fs::write(
            staged.join("SCOPE.json"),
            serde_json::to_vec(&json!({
                "test_only": true, "generation": fixture_generation,
                "original_signed_provider_reads": true, "receiver_witnesses_generated_locally": true,
                "real_admission": false,
            }))?,
        )?;
        Ok(())
    }

    struct Relay {
        input: io::Stdin,
        output: io::Stdout,
    }
    impl Read for Relay {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.input.read(buf)
        }
    }
    impl Write for Relay {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.output.flush()
        }
    }

    pub(crate) fn receive_isolated() -> io::Result<()> {
        let started = Instant::now();
        let raw = read_limited(Path::new("fragment-receiver.json"), 64 * 1024)?;
        let p: FragmentReceiver = serde_json::from_slice(&raw)?;
        check(
            matches!(
                p.fragment,
                ReadGrant::Campaign(_) | ReadGrant::UiQualification(_)
            ) || raw.len() <= 8192,
        )?;
        p.fragment.validate()?;
        parse_id(&p.peer)?;
        check(
            p.generation
                .parse::<u64>()
                .is_ok_and(|n| n != 0 && n.to_string() == p.generation),
        )?;
        let context = parse_id(&p.protocol)?;
        let reads = p.fragment.reads();
        let me = Identity::load(false)?;
        check(hex(&hash(&me.cert)) == p.identity)?;
        // A regular launch with the owner's file access fails before TLS.
        // The supervisor also verifies the real AppContainer token and Job.
        let denials = deny_files(&p.denied)?;
        let fresh = PathBuf::from(format!("received-{}", p.fragment.run()));
        fs::create_dir(&fresh)?;
        let received = Store::open(fresh.clone())?;
        let quota = WireQuota::new(planned_wire_window((reads.len() + 1) as u32)?)?;
        eprintln!(
            "{}",
            json!({"fragment_receiver_ready":true,"pid":std::process::id(),
            "run":p.fragment.run(),"identity":p.identity,"denials":denials,
            "generation":p.generation,"ready_qpc_ns":kvalah_platform::appcontainer::monotonic_ns()?})
        );
        let pair = Pair::open_relayed(
            Relay {
                input: io::stdin(),
                output: io::stdout(),
            },
            p.target,
            me.cert.clone(),
            me.key.to_vec(),
            &p.peer,
            &mut || Ok(()),
            quota.clone(),
        )?;
        let binding = pair.binding();
        let (commands, input) = mpsc::sync_channel(reads.len() + 1);
        for id in reads {
            commands.send(Ok(format!("G {id}\n"))).map_err(|_| bad())?;
        }
        commands
            .send(Ok(format!("X {}\n", hex(&[0; 32]))))
            .map_err(|_| bad())?;
        drop(commands);
        client(
            StorageLink {
                pair,
                guard: &mut |_: StorageAction| Ok(()),
                action: StorageAction::Setup,
            },
            &p.peer,
            context,
            received,
            &input,
            &mut io::stderr().lock(),
            Some(FragmentObservation {
                run: p.fragment.run(),
                generation: &p.generation,
                started,
            }),
        )?;
        let store = Store::open(fresh)?;
        check(store.count == p.fragment.unique().len())?;
        let (first, remaining) = reads.split_first().ok_or_else(bad)?;
        let (_, first_store_read) =
            StoreReadObservation::measure(first, || store.get(&parse_id(first)?)?.ok_or_else(bad))?;
        for id in remaining {
            check(
                store
                    .get(&parse_id(id)?)?
                    .is_some_and(|actual| actual.len() == LEN),
            )?;
        }
        let (rx, tx) = quota.traffic();
        let proof = FragmentRead {
            pid: std::process::id(),
            run: p.fragment.run().into(),
            object: p.fragment.subject()?,
            generation: p.generation,
            protocol: p.protocol,
            peer: p.peer,
            binding: hex(&binding),
            bytes: reads.len() * LEN,
            rx,
            tx,
            denials,
            objects: matches!(p.fragment, ReadGrant::Short(_)).then(|| reads.to_vec()),
            first_store_read: Some(first_store_read),
        };
        let signature = me
            .signer
            .sign(&SystemRandom::new(), &witness_message(&proof)?)
            .map_err(|_| bad())?;
        eprintln!(
            "{}",
            serde_json::to_string(&FragmentReadWitness {
                fragment_read: proof,
                signature: signature.as_ref().to_vec()
            })?
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_get_and_close_only() -> std::io::Result<()> {
        let fragment = ReadGrant::Single(SingleFragment {
            run: "a".repeat(16),
            object: "b".repeat(64),
        });
        let pinned = parse_id(&fragment.reads()[0])?;
        fragment.permits(0, b'G', pinned)?;
        fragment.permits(1, b'X', [0; 32])?;
        assert!(fragment.permits(0, b'G', [1; 32]).is_err());
        assert!(fragment.permits(0, b'P', pinned).is_err());
        assert!(fragment.permits(1, b'G', pinned).is_err());
        assert!(fragment.permits(0, b'X', [0; 32]).is_err());
        assert!(fragment.permits(1, b'X', pinned).is_err());
        Ok(())
    }

    #[test]
    fn read_sequence_pins_order_and_closes_after_approved_reads() -> std::io::Result<()> {
        let grant = ReadGrant::Short(ReadSequence {
            run: "1".repeat(16),
            reads: vec!["2".repeat(64), "3".repeat(64)],
        });
        grant.validate()?;
        let first = parse_id(&grant.reads()[0])?;
        let second = parse_id(&grant.reads()[1])?;
        assert!(grant.permits(0, b'G', second).is_err());
        grant.permits(0, b'G', first)?;
        assert!(grant.permits(1, b'G', first).is_err());
        grant.permits(1, b'G', second)?;
        assert!(grant.permits(1, b'X', [0; 32]).is_err());
        assert!(grant.permits(2, b'G', second).is_err());
        grant.permits(2, b'X', [0; 32])?;
        Ok(())
    }
}
