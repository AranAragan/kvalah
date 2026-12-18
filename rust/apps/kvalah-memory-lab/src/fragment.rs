//! One read-only object on the existing MT01 wire protocol.
use super::{Hash, check, parse_id};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SingleFragment {
    pub run: String,
    pub object: String,
}

impl SingleFragment {
    pub fn validate(&self) -> std::io::Result<()> {
        check(self.run.len() == 16 && self.run.bytes().all(|b| b.is_ascii_hexdigit()))?;
        parse_id(&self.object)?;
        Ok(())
    }

    pub(super) fn permits(&self, sequence: u32, op: u8, id: Hash) -> std::io::Result<()> {
        self.validate()?;
        check(match (sequence, op) {
            (0, b'G') => id == parse_id(&self.object)?,
            (1, b'X') => id == [0; 32],
            _ => false,
        })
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
        hash, hex, planned_wire_window, read_limited,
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
        pub fragment: SingleFragment,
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
        check(record.len() <= 4096)?;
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
        let p: FragmentReceiver =
            serde_json::from_slice(&read_limited(Path::new("fragment-receiver.json"), 8192)?)?;
        p.fragment.validate()?;
        parse_id(&p.peer)?;
        check(
            p.generation
                .parse::<u64>()
                .is_ok_and(|n| n != 0 && n.to_string() == p.generation),
        )?;
        let context = parse_id(&p.protocol)?;
        let object = parse_id(&p.fragment.object)?;
        let me = Identity::load(false)?;
        check(hex(&hash(&me.cert)) == p.identity)?;
        // A regular launch with the owner's file access fails before TLS.
        // The supervisor also verifies the real AppContainer token and Job.
        let denials = deny_files(&p.denied)?;
        let fresh = PathBuf::from(format!("received-{}", p.fragment.run));
        fs::create_dir(&fresh)?;
        let received = Store::open(fresh.clone())?;
        let quota = WireQuota::new(planned_wire_window(2)?)?;
        eprintln!(
            "{}",
            json!({"fragment_receiver_ready":true,"pid":std::process::id(),
            "run":p.fragment.run,"identity":p.identity,"denials":denials})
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
        let (commands, input) = mpsc::sync_channel(2);
        commands
            .send(Ok(format!("G {}\n", p.fragment.object)))
            .map_err(|_| bad())?;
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
        )?;
        let store = Store::open(fresh)?;
        check(store.count == 1)?;
        let bytes = store.get(&object)?.ok_or_else(bad)?;
        check(bytes.len() == LEN)?;
        let (rx, tx) = quota.traffic();
        let proof = FragmentRead {
            pid: std::process::id(),
            run: p.fragment.run,
            object: p.fragment.object,
            generation: p.generation,
            protocol: p.protocol,
            peer: p.peer,
            binding: hex(&binding),
            bytes: bytes.len(),
            rx,
            tx,
            denials,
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
        let fragment = SingleFragment {
            run: "a".repeat(16),
            object: "b".repeat(64),
        };
        let pinned = parse_id(&fragment.object)?;
        fragment.permits(0, b'G', pinned)?;
        fragment.permits(1, b'X', [0; 32])?;
        assert!(fragment.permits(0, b'G', [1; 32]).is_err());
        assert!(fragment.permits(0, b'P', pinned).is_err());
        assert!(fragment.permits(1, b'G', pinned).is_err());
        assert!(fragment.permits(0, b'X', [0; 32]).is_err());
        assert!(fragment.permits(1, b'X', pinned).is_err());
        Ok(())
    }
}
