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

    pub fn spki_base64(&self) -> Result<String> {
        let encoded = self
            .key
            .to_public_key_der()
            .map_err(|_| err(ErrorCode::BadSignature))?;
        if sha256(encoded.as_bytes()) != self.digest {
            return Err(err(ErrorCode::BadSignature));
        }
        Ok(STANDARD.encode(encoded.as_bytes()))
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
    fn sign_pairing(
        &self,
        _device: &DeviceId,
        _challenge: &str,
        _code_mac: &str,
    ) -> Result<String> {
        Err(err(ErrorCode::ForbiddenScope))
    }
}

pub struct WorkerRecord {
    canonical: Vec<u8>,
    device: DeviceId,
}

impl WorkerRecord {
    /// The training result is a separate signing domain from both evaluation records and manifests.
    pub fn training(input: &[u8]) -> Result<Self> {
        let canonical = canonical_json(
            input,
            Limits {
                input_bytes: 64 * 1024,
                output_bytes: 64 * 1024,
                ..Default::default()
            },
        )?;
        let v: Value =
            serde_json::from_slice(&canonical).map_err(|_| err(ErrorCode::InvalidSchema))?;
        let digest = |k: &str| {
            v[k].as_str()
                .and_then(|s| s.parse::<Sha256Digest>().ok())
                .is_some()
        };
        if v["format"] != "kvalah-fusion-training-receipt/1"
            || v.get("kind").is_some()
            || v.get("method").is_some()
            || v["status"] != "UPDATE_READY"
            || v["frozen_unchanged"] != true
            || v["assignment_id"]
                .as_str()
                .and_then(|s| s.parse::<kvalah_core::AssignmentId>().ok())
                .is_none()
            || !["parent_sha256", "train_sha256", "update_sha256"]
                .iter()
                .all(|k| digest(k))
            || (!v["round_contract_sha256"].is_null() && !digest("round_contract_sha256"))
            || v["steps"].as_u64().is_none_or(|n| n == 0)
            || v["supervised_tokens"].as_u64().is_none_or(|n| n == 0)
            || !v["runtime"].is_object()
            || !v["metrics"].is_object()
            || !v["governor_events"].is_array()
        {
            return Err(err(ErrorCode::ForbiddenScope));
        }
        let device = v["device_id"]
            .as_str()
            .ok_or_else(|| err(ErrorCode::ForbiddenScope))?
            .parse()?;
        Ok(Self { canonical, device })
    }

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

/// In-memory signer for an installation's Ed25519 key. Its caller owns
/// provisioning, including the OS-protected key store used by Desktop.
pub struct WorkerSigningKey {
    signing: SigningKey,
    identity: PublicIdentity,
    device: DeviceId,
}

impl WorkerSigningKey {
    /// Prove possession locally in a separate signing domain from KC2 claims,
    /// pairing and receipts.
    pub fn prove_workspace(
        &self,
        expected: &PublicIdentity,
        scope: &[u8; 32],
        nonce: &[u8; 32],
    ) -> Result<()> {
        let message = [
            b"KVALAH-WORKSPACE-KEY/1\0".as_slice(),
            scope.as_slice(),
            nonce.as_slice(),
        ]
        .concat();
        let signature = STANDARD.encode(self.signing.sign(&message).to_bytes());
        expected.verify(&message, &signature)
    }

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

impl SecretStore for WorkerSigningKey {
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

    fn sign_pairing(&self, device: &DeviceId, challenge: &str, code_mac: &str) -> Result<String> {
        if device != &self.device
            || challenge.len() != 32
            || code_mac.len() != 44
            || STANDARD.decode(challenge).ok().map(|v| v.len()) != Some(24)
            || STANDARD.decode(code_mac).ok().map(|v| v.len()) != Some(32)
        {
            return Err(err(ErrorCode::ForbiddenScope));
        }
        let public = self.identity.spki_base64()?;
        let payload = format!("KC2-PAIR\n{challenge}\n{code_mac}\n{public}\n{device}");
        Ok(STANDARD.encode(self.signing.sign(payload.as_bytes()).to_bytes()))
    }
}
