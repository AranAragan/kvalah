use crate::canonical::{Limits, canonical_json};
use crate::hash::sha256;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey, pkcs8::DecodePublicKey};
use kvalah_core::{DeviceId, ErrorCode, KvalahError, Result, Timestamp};
use url::Url;

pub fn coordinator_request_target(target: &str) -> Result<String> {
    let invalid = || {
        KvalahError::new(
            ErrorCode::InvalidSchema,
            "invalid Coordinator request target",
        )
    };
    let base = Url::parse("https://coordinator").map_err(|_| invalid())?;
    let parsed = base.join(target).map_err(|_| invalid())?;
    let mut target = parsed.path().to_owned();
    if let Some(query) = parsed.query().filter(|q| !q.is_empty()) {
        target.push('?');
        target.push_str(query);
    }
    Ok(target)
}

pub fn kc2_signing_bytes(
    method: &str,
    request_target: &str,
    body: &[u8],
    timestamp: Timestamp,
    nonce: &str,
    device: &DeviceId,
) -> Result<Vec<u8>> {
    if method.is_empty()
        || !method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_\x60|~".contains(&b))
        || nonce.len() != 32
        || !nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(KvalahError::new(
            ErrorCode::InvalidSchema,
            "invalid KC2 method or nonce",
        ));
    }
    let signed_path = coordinator_request_target(request_target)?;
    Ok(format!(
        "KC2\n{}\n{}\n{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        signed_path,
        sha256(body),
        timestamp.get(),
        nonce,
        device
    )
    .into_bytes())
}

// Public-key verification for parity vectors. Provisioning and TLS belong to RUST-02.
pub fn verify_ed25519_spki(public_key: &str, message: &[u8], signature: &str) -> Result<()> {
    let bad = || {
        KvalahError::new(
            ErrorCode::BadSignature,
            "invalid Ed25519 signature or public key",
        )
    };
    if public_key.len() > 128 || signature.len() > 128 {
        return Err(bad());
    }
    let der = STANDARD.decode(public_key).map_err(|_| bad())?;
    let key = VerifyingKey::from_public_key_der(&der).map_err(|_| bad())?;
    let raw_signature = STANDARD.decode(signature).map_err(|_| bad())?;
    let signature = Signature::from_slice(&raw_signature).map_err(|_| bad())?;
    key.verify_strict(message, &signature).map_err(|_| bad())
}

pub fn verify_signed_json(
    public_key: &str,
    payload: &[u8],
    signature: &str,
    limits: Limits,
) -> Result<()> {
    let bytes = canonical_json(payload, limits)?;
    verify_ed25519_spki(public_key, &bytes, signature)
}
