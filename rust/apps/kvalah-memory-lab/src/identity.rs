//! One lab identity per app-private directory. Only the public fingerprint
//! leaves the device during enrollment. The key is never obtained from a peer.
use super::*;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use zeroize::Zeroizing;

fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut b = vec![tag];
    match body.len() {
        n @ 0..=127 => b.push(n as u8),
        n @ 128..=255 => b.extend_from_slice(&[129, n as u8]),
        n => {
            b.push(130);
            b.extend_from_slice(&u16::try_from(n).expect("fixed certificate").to_be_bytes());
        }
    }
    b.extend_from_slice(body);
    b
}

fn seq(fields: &[&[u8]]) -> Vec<u8> {
    der(48, &fields.concat())
}
fn bits(bytes: &[u8]) -> Vec<u8> {
    der(3, &[&[0][..], bytes].concat())
}

// X.509 v3, self-issued, digital signature only. Kvalah verifies both the
// complete DER pin and signature. This fixed validity bounds this lab build.
pub(super) fn certificate(k: &EcdsaKeyPair) -> io::Result<Vec<u8>> {
    let alg = seq(&[&der(6, &[42, 134, 72, 206, 61, 4, 3, 2])]);
    let ec = seq(&[
        &der(6, &[42, 134, 72, 206, 61, 2, 1]),
        &der(6, &[42, 134, 72, 206, 61, 3, 1, 7]),
    ]);
    let name = seq(&[&der(
        49,
        &seq(&[&der(6, &[85, 4, 3]), &der(12, b"Kvalah MT01")]),
    )]);
    let spki = seq(&[&ec, &bits(k.public_key().as_ref())]);
    let serial = Sha256::digest(&spki);
    let key_usage = seq(&[
        &der(6, &[85, 29, 15]),
        &der(1, &[255]),
        &der(4, &der(3, &[7, 128])),
    ]);
    let body = seq(&[
        &der(160, &der(2, &[2])),
        &der(2, &[&[1][..], &serial[..15]].concat()),
        &alg,
        &name,
        &seq(&[&der(23, b"261201000000Z"), &der(23, b"270131235959Z")]),
        &name,
        &spki,
        &der(163, &seq(&[&key_usage])),
    ]);
    let signature = k.sign(&SystemRandom::new(), &body).map_err(|_| bad())?;
    Ok(seq(&[&body, &alg, &bits(signature.as_ref())]))
}

pub(super) struct Identity {
    pub cert: Vec<u8>,
    pub key: Zeroizing<Vec<u8>>,
    pub signer: EcdsaKeyPair,
}
impl Identity {
    pub fn load(new: bool) -> io::Result<Self> {
        let rng = SystemRandom::new();
        let alg = &ECDSA_P256_SHA256_ASN1_SIGNING;
        let key = if new {
            let doc = EcdsaKeyPair::generate_pkcs8(alg, &rng).map_err(|_| bad())?;
            save(Path::new("identity.pk8"), doc.as_ref())?;
            Zeroizing::new(doc.as_ref().to_vec())
        } else {
            Zeroizing::new(read_limited(Path::new("identity.pk8"), 512)?)
        };
        let signer = EcdsaKeyPair::from_pkcs8(alg, &key, &rng).map_err(|_| bad())?;
        let cert = if new {
            let bytes = certificate(&signer)?;
            save(Path::new("identity.der"), &bytes)?;
            bytes
        } else {
            read_limited(Path::new("identity.der"), 1024)?
        };
        Ok(Self { cert, key, signer })
    }
}
