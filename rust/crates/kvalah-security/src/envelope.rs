use crate::{PublicIdentity, err};
use kvalah_core::{AssignmentId, DeviceId, ErrorCode, Result, Sha256Digest, Timestamp};
use kvalah_protocol::canonical::{Limits, canonical_json};
use kvalah_protocol::dto::{Backend, EvaluationOperation};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};

const FUSION_FORMAT: &str = "kvalah-expert-fusion/v1";
const MAX_ENVELOPE: usize = 4 << 20;

#[derive(Debug, Eq, PartialEq)]
pub enum EnvelopeKind {
    Manifest,
    Record,
}

/// Signature validity alone does not authorize performing an evaluation or
/// accessing an artifact. Apply a scope check and the relevant domain gates.
pub struct VerifiedEnvelope {
    kind: EnvelopeKind,
    canonical: Vec<u8>,
}
pub struct EvaluationScope<'a> {
    pub device: &'a DeviceId,
    pub assignment: &'a AssignmentId,
    pub evaluation_id: &'a str,
    pub operation: EvaluationOperation,
    pub backend: &'a Backend,
    pub model: Sha256Digest,
}
pub struct StorageScope<'a> {
    pub device: &'a DeviceId,
    pub device_key: &'a PublicIdentity,
    pub assignment: &'a AssignmentId,
    pub artifact: Sha256Digest,
    pub peer: &'a str,
    pub peer_fingerprint: &'a str,
}
impl VerifiedEnvelope {
    pub fn kind(&self) -> &EnvelopeKind {
        &self.kind
    }
    pub fn canonical_payload(&self) -> &[u8] {
        &self.canonical
    }

    fn manifest(&self) -> Result<Value> {
        if self.kind != EnvelopeKind::Manifest {
            return Err(err(ErrorCode::ForbiddenScope));
        }
        serde_json::from_slice(&self.canonical).map_err(|_| err(ErrorCode::InvalidSchema))
    }

    pub fn authorize_evaluation(
        &self,
        expected: &EvaluationScope<'_>,
        now: Timestamp,
    ) -> Result<()> {
        let m = self.manifest()?;
        if m["kind"] != "evaluation-only" || m["protocol_version"] != 1 {
            return Err(err(ErrorCode::UnsupportedProtocol));
        }
        if !matches!(expected.backend, Backend::Cuda | Backend::Mlx)
            || m["backend"] != serde_json::json!(expected.backend)
            || m["device_id"] != expected.device.as_str()
            || m["model_sha256"] != expected.model.to_string()
        {
            return Err(err(ErrorCode::ModelUnverified));
        }
        if m["evaluation_id"] != expected.evaluation_id
            || m["assignment_id"] != expected.assignment.as_str()
            || m["operation"] != serde_json::json!(expected.operation)
        {
            return Err(err(ErrorCode::ForbiddenScope));
        }
        let deadline = m["expiration"]
            .as_u64()
            .and_then(|v| Timestamp::try_from(v).ok());
        let lease = m["lease_expires_at"]
            .as_u64()
            .and_then(|v| Timestamp::try_from(v).ok());
        if !matches!((lease,deadline),(Some(lease),Some(deadline)) if now < lease && lease <= deadline)
        {
            return Err(err(ErrorCode::LeaseExpired));
        }
        Ok(())
    }

    pub fn authorize_storage(&self, expected: &StorageScope<'_>, now: Timestamp) -> Result<()> {
        let m = self.manifest()?;
        let allowed = m["kind"] == "storage-read"
            && m["device"] == expected.device.as_str()
            && m["task"] == expected.assignment.as_str()
            && m["artifact"] == expected.artifact.to_string()
            && m["peer"] == expected.peer
            && m["fingerprint"] == expected.peer_fingerprint
            && m["device_key"]
                .as_str()
                .and_then(|k| PublicIdentity::from_spki_b64(k).ok())
                .is_some_and(|key| key.digest() == expected.device_key.digest())
            && m["expires"]
                .as_u64()
                .and_then(|v| Timestamp::try_from(v).ok())
                .is_some_and(|exp| exp > now && exp.get() - now.get() <= 240_000);
        if allowed {
            Ok(())
        } else {
            Err(err(ErrorCode::ForbiddenScope))
        }
    }
}

pub fn verify_envelope(input: &[u8], key: &PublicIdentity) -> Result<VerifiedEnvelope> {
    if input.len() > MAX_ENVELOPE {
        return Err(err(ErrorCode::TooLarge));
    }
    #[derive(Deserialize)]
    struct Wire<'a> {
        #[serde(borrow)]
        manifest: Option<&'a RawValue>,
        #[serde(borrow)]
        record: Option<&'a RawValue>,
        signature: &'a str,
    }
    let wire: Wire<'_> =
        serde_json::from_slice(input).map_err(|_| err(ErrorCode::InvalidSchema))?;
    let (kind, raw) = match (wire.manifest, wire.record) {
        (Some(m), None) => (EnvelopeKind::Manifest, m),
        (None, Some(r)) => (EnvelopeKind::Record, r),
        _ => return Err(err(ErrorCode::InvalidSchema)),
    };
    let canonical = canonical_json(
        raw.get().as_bytes(),
        Limits {
            input_bytes: MAX_ENVELOPE,
            output_bytes: MAX_ENVELOPE,
            ..Limits::default()
        },
    )?;
    key.verify(&canonical, wire.signature).map_err(|e| {
        // Fusion verifyEnvelope reports INVALID_SCHEMA for a bad manifest;
        // Worker receipt/calibration verification uses BAD_SIGNATURE.
        if kind == EnvelopeKind::Manifest {
            err(ErrorCode::InvalidSchema)
        } else {
            e
        }
    })?;
    #[derive(Deserialize)]
    struct Header {
        format: Option<String>,
    }
    // Verify an actual object in either case; serde's RawValue is also able
    // to borrow scalars, which are not authorized signed records.
    if canonical.first() != Some(&b'{') {
        return Err(err(ErrorCode::InvalidSchema));
    }
    if kind == EnvelopeKind::Manifest {
        let header: Header =
            serde_json::from_slice(&canonical).map_err(|_| err(ErrorCode::InvalidSchema))?;
        if header.format.as_deref() != Some(FUSION_FORMAT) {
            return Err(err(ErrorCode::InvalidSchema));
        }
    }
    Ok(VerifiedEnvelope { kind, canonical })
}
