use crate::{Kc2Request, err};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{
    Signature, Signer, SigningKey, VerifyingKey,
    pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePublicKey},
};
use kvalah_core::{DeviceId, ErrorCode, Result, Sha256Digest};
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::sha256,
};
use serde_json::Value;
use zeroize::Zeroizing;

const MAX_KEY_B64: usize = 192;

#[derive(Clone)]
pub struct PublicIdentity {
    key: VerifyingKey,
    digest: Sha256Digest,
}

impl PublicIdentity {
    pub fn from_spki_b64(input: &str) -> Result<Self> {
        if input.len() > MAX_KEY_B64 {
            return Err(err(ErrorCode::TooLarge));
        }
        let der = STANDARD
            .decode(input)
            .map_err(|_| err(ErrorCode::BadSignature))?;
        let key =
            VerifyingKey::from_public_key_der(&der).map_err(|_| err(ErrorCode::BadSignature))?;
        if key.is_weak() {
            return Err(err(ErrorCode::BadSignature));
        }
        Ok(Self {
            key,
            digest: sha256(&der),
        })
    }

    /// SHA-256 of the enrolled DER bytes, before display truncation.
    pub fn digest(&self) -> Sha256Digest {
        self.digest
    }

    /// Display-only Node keyFingerprint. Never use the short ID as a trust anchor.
    pub fn fingerprint(&self) -> String {
        let hex = self.digest.to_string();
        format!(
            "{}-{}-{}-{}",
            &hex[..4],
            &hex[4..8],
            &hex[8..12],
            &hex[12..16]
        )
    }

    pub fn verify(&self, signed_bytes: &[u8], signature_b64: &str) -> Result<()> {
        if signature_b64.len() != 88 {
            return Err(err(ErrorCode::BadSignature));
        }
        let mut bytes = [0u8; 64];
        if STANDARD.decode_slice(signature_b64, &mut bytes).ok() != Some(bytes.len()) {
            return Err(err(ErrorCode::BadSignature));
        }
        self.key
            .verify_strict(signed_bytes, &Signature::from_bytes(&bytes))
            .map_err(|_| err(ErrorCode::BadSignature))
    }
}

/// Operation-specific signing boundary. The desktop secret owner can implement
/// these methods without exposing decrypted PKCS#8 or general-purpose signing.
pub trait SecretStore {
    fn identity(&self) -> &PublicIdentity;
    fn sign_request(&self, request: &Kc2Request<'_>) -> Result<String>;
    fn sign_record(&self, record: &WorkerRecord) -> Result<String>;
}

pub struct WorkerRecord {
    canonical: Vec<u8>,
    device: DeviceId,
}

impl WorkerRecord {
    /// Only an identified Worker receipt or an identified evaluation calibration.
    pub fn parse(input: &[u8]) -> Result<Self> {
        let canonical = canonical_json(
            input,
            Limits {
                input_bytes: 1 << 20,
                output_bytes: 1 << 20,
                ..Limits::default()
            },
        )?;
        let document: Value =
            serde_json::from_slice(&canonical).map_err(|_| err(ErrorCode::InvalidSchema))?;
        if document.get("format").is_some() || document.get("kind").is_some() {
            return Err(err(ErrorCode::ForbiddenScope));
        }
        let raw_device = if document["method"] == "fusion-evaluation-cold-warm-v1"
            && document["profile"]["purpose"] == "fusion-evaluation"
            && document["profile"]["device_id"] == document["device_id"]
        {
            document["profile"]["device_id"].as_str()
        } else if document.get("method").is_none()
            && document["status"] == "COMPLETE"
            && document["assignment_id"].is_string()
            && document["evaluation_id"].is_string()
        {
            document["device_id"].as_str()
        } else {
            None
        };
        let device = raw_device
            .ok_or_else(|| err(ErrorCode::ForbiddenScope))?
            .parse()?;
        Ok(Self { canonical, device })
    }
}

/// Isolated in-memory provider for generated test identities. The daemon does
/// not instantiate this provider or read any production credential.
pub struct SyntheticSecretStore {
    signing: SigningKey,
    identity: PublicIdentity,
    device: DeviceId,
}

impl SyntheticSecretStore {
    pub fn from_pkcs8_b64(device: DeviceId, pkcs8_b64: &str) -> Result<Self> {
        if pkcs8_b64.len() > MAX_KEY_B64 {
            return Err(err(ErrorCode::TooLarge));
        }
        let der = Zeroizing::new(
            STANDARD
                .decode(pkcs8_b64)
                .map_err(|_| err(ErrorCode::BadSignature))?,
        );
        let signing = SigningKey::from_pkcs8_der(&der).map_err(|_| err(ErrorCode::BadSignature))?;
        let public_der = signing
            .verifying_key()
            .to_public_key_der()
            .map_err(|_| err(ErrorCode::BadSignature))?;
        let identity = PublicIdentity::from_spki_b64(&STANDARD.encode(public_der.as_bytes()))?;
        Ok(Self {
            signing,
            identity,
            device,
        })
    }
}

impl SecretStore for SyntheticSecretStore {
    fn identity(&self) -> &PublicIdentity {
        &self.identity
    }

    fn sign_request(&self, request: &Kc2Request<'_>) -> Result<String> {
        if request.device != &self.device {
            return Err(err(ErrorCode::ForbiddenScope));
        }
        Ok(STANDARD.encode(self.signing.sign(&request.signing_bytes()?).to_bytes()))
    }

    fn sign_record(&self, record: &WorkerRecord) -> Result<String> {
        if record.device != self.device {
            return Err(err(ErrorCode::ForbiddenScope));
        }
        Ok(STANDARD.encode(self.signing.sign(&record.canonical).to_bytes()))
    }
}
