//! Token-free endpoint confirmation for previously enrolled peers.
use super::{hex, now_ms, secret, valid_peer_address};
use crate::lan::valid_id;
use kvalah_storage::Directory;
use ring::{
    hmac,
    signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{io, net::SocketAddr};
use zeroize::Zeroizing;

const FORMAT: &str = "kvalah-peer-endpoint/1";
const KEY_FILE: &str = ".peer-endpoint-signing-key";
pub(super) const WINDOW_MS: u64 = 60_000;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Claim {
    format: String,
    pub(super) server: String,
    pub(super) client: String,
    pub(super) endpoint: SocketAddr,
    pub(super) nonce: String,
    requested_at_ms: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Challenge {
    pub(super) claim: Claim,
    mac: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proof {
    pub(super) info: Value,
    signature: String,
}

fn refused() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "peer endpoint proof rejected",
    )
}

fn decode_hex<const N: usize>(value: &str) -> io::Result<[u8; N]> {
    let digits = value.as_bytes();
    if digits.len() != 2 * N {
        return Err(refused());
    }
    let digit = |byte| match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(refused()),
    };
    let mut result = [0; N];
    for (pair, decoded) in digits.as_chunks::<2>().0.iter().zip(&mut result) {
        *decoded = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Ok(result)
}

fn bytes(domain: &[u8], value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut message = domain.to_vec();
    serde_json::to_writer(&mut message, value)?;
    Ok(message)
}

fn claim_bytes(claim: &Claim) -> io::Result<Vec<u8>> {
    if claim.format != FORMAT
        || !valid_id(&claim.server)
        || !valid_id(&claim.client)
        || claim.server == claim.client
        || !valid_peer_address(claim.endpoint)
    {
        return Err(refused());
    }
    decode_hex::<32>(&claim.nonce)?;
    bytes(b"Kvalah endpoint request\0", claim)
}

fn response_bytes(claim: &Claim, info: &Value) -> io::Result<Vec<u8>> {
    bytes(b"Kvalah endpoint response\0", &(claim, info))
}

impl Challenge {
    pub(super) fn new(
        server: &str,
        client: &str,
        endpoint: SocketAddr,
        verifier: &str,
    ) -> io::Result<Self> {
        let claim = Claim {
            format: FORMAT.into(),
            server: server.into(),
            client: client.into(),
            endpoint,
            nonce: hex(&secret::<32>()?),
            requested_at_ms: now_ms(),
        };
        let key = hmac::Key::new(hmac::HMAC_SHA256, verifier.as_bytes());
        let mac = hex(hmac::sign(&key, &claim_bytes(&claim)?).as_ref());
        Ok(Self { claim, mac })
    }

    pub(super) fn authorize(&self, verifier: &str) -> io::Result<()> {
        if now_ms().abs_diff(self.claim.requested_at_ms) > WINDOW_MS {
            return Err(refused());
        }
        let key = hmac::Key::new(hmac::HMAC_SHA256, verifier.as_bytes());
        hmac::verify(
            &key,
            &claim_bytes(&self.claim)?,
            &decode_hex::<32>(&self.mac)?,
        )
        .map_err(|_| refused())
    }

    pub(super) fn verify(&self, proof: Proof, pinned_key: &str) -> io::Result<Value> {
        let key = decode_hex::<32>(pinned_key)?;
        let signature = decode_hex::<64>(&proof.signature)?;
        UnparsedPublicKey::new(&ED25519, key)
            .verify(&response_bytes(&self.claim, &proof.info)?, &signature)
            .map_err(|_| refused())?;
        if proof.info["id"] != self.claim.server
            || proof.info["app"] != "kvalah"
            || proof.info["endpointProofKey"] != pinned_key
        {
            return Err(refused());
        }
        Ok(proof.info)
    }
}

pub(super) struct EndpointKey(Ed25519KeyPair);

impl EndpointKey {
    pub(super) fn open(profile: &Directory) -> io::Result<Self> {
        let seed = match profile.read(KEY_FILE, 32).map_err(io::Error::other)? {
            Some(bytes) => Zeroizing::new(bytes),
            None => {
                let bytes = Zeroizing::new(secret::<32>()?.to_vec());
                profile.create(KEY_FILE, &bytes).map_err(io::Error::other)?;
                bytes
            }
        };
        Ed25519KeyPair::from_seed_unchecked(&seed)
            .map(Self)
            .map_err(|_| io::Error::other("peer endpoint key cannot be loaded"))
    }

    pub(super) fn public_key(&self) -> String {
        hex(self.0.public_key().as_ref())
    }

    pub(super) fn prove(&self, challenge: &Challenge, info: Value) -> io::Result<Proof> {
        let signature = hex(self
            .0
            .sign(&response_bytes(&challenge.claim, &info)?)
            .as_ref());
        Ok(Proof { info, signature })
    }
}

pub(super) fn valid_key(value: &str) -> bool {
    decode_hex::<32>(value).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn verifies_only_the_enrolled_key_for_the_fresh_endpoint_claim() {
        let home = kvalah_platform::private_tempdir().unwrap();
        let profile = Directory::open(home.path()).unwrap();
        let key = EndpointKey::open(&profile).unwrap();
        let enrolled = key.public_key();
        assert_eq!(EndpointKey::open(&profile).unwrap().public_key(), enrolled);
        let verifier = "fixture-admission-verifier";
        let challenge = |address: &str| {
            Challenge::new(
                "peer-fixture",
                "host-fixture",
                address.parse().unwrap(),
                verifier,
            )
            .unwrap()
        };
        let request = challenge("127.0.0.1:45001");
        let info = json!({"app":"kvalah","id":"peer-fixture","endpointProofKey":enrolled});
        assert!(request.authorize(verifier).is_ok());
        assert!(request.authorize("revoked fixture verifier").is_err());
        assert_eq!(
            request
                .verify(key.prove(&request, info.clone()).unwrap(), &enrolled)
                .unwrap(),
            info
        );
        assert!(
            challenge("127.0.0.1:45002")
                .verify(key.prove(&request, info.clone()).unwrap(), &enrolled)
                .is_err()
        );
        assert!(
            challenge("127.0.0.1:45001")
                .verify(key.prove(&request, info.clone()).unwrap(), &enrolled)
                .is_err()
        );
        assert!(
            request
                .verify(key.prove(&request, info).unwrap(), &"24".repeat(32))
                .is_err()
        );
    }
}
