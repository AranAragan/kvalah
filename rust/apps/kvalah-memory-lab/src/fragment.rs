//! Locally authorized read-only transfers on the existing MT01 wire protocol.
use super::{Hash, check, hash, hex, parse_id};
use crate::{
    campaign::{self, Cache},
    short_pages::Role,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SingleFragment {
    pub run: String,
    pub object: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReadSequence {
    pub run: String,
    pub reads: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignReads {
    pub run: String,
    pub role: Role,
    pub cache: Cache,
    pub reads: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ReadGrant {
    Single(SingleFragment),
    Short(ReadSequence),
    Campaign(CampaignReads),
}

impl ReadGrant {
    pub fn run(&self) -> &str {
        match self {
            Self::Single(grant) => &grant.run,
            Self::Short(grant) => &grant.run,
            Self::Campaign(grant) => &grant.run,
        }
    }

    pub fn reads(&self) -> &[String] {
        match self {
            Self::Single(grant) => std::slice::from_ref(&grant.object),
            Self::Short(grant) => &grant.reads,
            Self::Campaign(grant) => &grant.reads,
        }
    }

    pub fn validate(&self) -> std::io::Result<()> {
        check(self.run().len() == 16 && self.run().bytes().all(|b| b.is_ascii_hexdigit()))?;
        match self {
            Self::Campaign(grant) => campaign::check_reads(grant.role, grant.cache, &grant.reads)?,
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
            Self::Short(_) | Self::Campaign(_) => Ok(hex(&hash(&serde_json::to_vec(self)?))),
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

#[cfg(windows)]
pub use receiver::{FragmentRead, FragmentReceiver, verify_fragment_read};

#[cfg(windows)]
pub(super) use receiver::receive_isolated;

#[cfg(windows)]
mod receiver {
    use super::*;
    use crate::{
        Identity, LEN, Pair, StorageAction, StorageLink, Store, WireQuota, bad, client, deny_files,
        planned_wire_window, read_limited,
    };
    use ring::{
        rand::SystemRandom,
        signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey},
    };
    use serde_json::json;
    use std::{
        fs,
        io::{self, Read, Write},
        net::SocketAddrV4,
        path::{Path, PathBuf},
        sync::mpsc,
    };
    use x509_parser::prelude::{FromDer, X509Certificate};
    const READ_WITNESS: &[u8] = b"Kvalah-MT01-fragment-read/v1\0";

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
        pub denials: Vec<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub objects: Option<Vec<String>>,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Witness {
        fragment_read: FragmentRead,
        signature: Vec<u8>,
    }

    fn witness_message(report: &FragmentRead) -> io::Result<Vec<u8>> {
        let mut message = READ_WITNESS.to_vec();
        message.extend(serde_json::to_vec(report)?);
        Ok(message)
    }

    pub fn verify_fragment_read(cert: &[u8], record: &[u8]) -> io::Result<FragmentRead> {
        check(record.len() <= 8192)?;
        let witness: Witness = serde_json::from_slice(record)?;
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
        let raw = read_limited(Path::new("fragment-receiver.json"), 64 * 1024)?;
        let p: FragmentReceiver = serde_json::from_slice(&raw)?;
        check(matches!(p.fragment, ReadGrant::Campaign(_)) || raw.len() <= 8192)?;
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
            "run":p.fragment.run(),"identity":p.identity,"denials":denials})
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
            true,
        )?;
        let store = Store::open(fresh)?;
        check(store.count == p.fragment.unique().len())?;
        for id in reads {
            check(
                store
                    .get(&parse_id(id)?)?
                    .is_some_and(|data| data.len() == LEN),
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
        };
        let signature = me
            .signer
            .sign(&SystemRandom::new(), &witness_message(&proof)?)
            .map_err(|_| bad())?;
        eprintln!(
            "{}",
            serde_json::to_string(&Witness {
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
