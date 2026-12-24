//! Shared broker page signature validation for the launcher and offline reviewers.
use crate::{bad, check};
use ring::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use x509_parser::prelude::{FromDer, X509Certificate};

pub const SHORT_PROOF_LIMIT: u64 = 128 * 1024;
pub const CAMPAIGN_PROOF_LIMIT: u64 = 1024 * 1024;

pub(super) fn page_message(receipt: &Value) -> io::Result<Vec<u8>> {
    let mut message = b"Kvalah-MT01-short-page/v1\0".to_vec();
    message.extend(serde_json::to_vec(receipt)?);
    Ok(message)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SignedPageProof {
    pub(super) receipt: Value,
    pub(super) signature: Vec<u8>,
}

pub fn verify_page_proof(cert: &[u8], bytes: &[u8]) -> io::Result<Value> {
    check(bytes.len() as u64 <= CAMPAIGN_PROOF_LIMIT)?;
    let proof: SignedPageProof = serde_json::from_slice(bytes)?;
    check(
        matches!(
            proof.receipt["selection"].as_str(),
            Some("score-four" | crate::ui_qualification::MODE)
        ) || bytes.len() as u64 <= SHORT_PROOF_LIMIT,
    )?;
    let (rest, cert) = X509Certificate::from_der(cert).map_err(|_| bad())?;
    check(rest.is_empty() && proof.signature.len() <= 72)?;
    UnparsedPublicKey::new(
        &ECDSA_P256_SHA256_ASN1,
        cert.public_key().subject_public_key.data.as_ref(),
    )
    .verify(&page_message(&proof.receipt)?, &proof.signature)
    .map_err(|_| bad())?;
    Ok(proof.receipt)
}
