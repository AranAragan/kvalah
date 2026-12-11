//! Signed regional plans and FP64 partials shared with the Node Fusion runtime.
use crate::{canonical, error, experts};
use kvalah_core::{ErrorCode, MAX_SAFE_INTEGER, Result, Sha256Digest, Timestamp};
use kvalah_protocol::hash::sha256;
use kvalah_security::{EnvelopeKind, PublicIdentity, verify_envelope};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const DAY: u64 = 86_400_000;
const MAX_BYTES: usize = 128 << 20;
const MANIFEST_LIMIT: usize = 1 << 20;
const FORMAT: &str = "kvalah-expert-fusion/v1";

#[derive(Deserialize)]
struct Authority {
    id: String,
    #[serde(rename = "publicKey")]
    public_key: String,
}
#[derive(Deserialize)]
struct Contract {
    kind: String,
    format: String,
    round: experts::Round,
    expert: experts::Expert,
    assignments: Vec<experts::Assignment>,
    regions: Vec<Authority>,
    expires: u64,
    max_norm: f64,
}
pub struct Plan {
    contract: Contract,
    digest: Sha256Digest,
    layout: BTreeMap<String, usize>,
    bytes: usize,
}

pub struct Bundle {
    pub envelope: Value,
    pub bytes: Vec<u8>,
}

fn invalid() -> kvalah_core::KvalahError {
    error(
        ErrorCode::InvalidSchema,
        "invalid regional aggregation plan",
    )
}
fn name(text: &str) -> bool {
    (1..=128).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}
fn verified(envelope: &Value, authority: &PublicIdentity) -> Result<Vec<u8>> {
    let bytes = canonical(envelope, MANIFEST_LIMIT)?;
    let proof = verify_envelope(&bytes, authority)?;
    if proof.kind() != &EnvelopeKind::Manifest {
        return Err(invalid());
    }
    Ok(proof.canonical_payload().to_vec())
}

impl Plan {
    pub fn open(envelope: &Value, authority: &PublicIdentity, now: Timestamp) -> Result<Self> {
        let encoded = verified(envelope, authority)?;
        Self::validate(encoded, now)
    }

    pub fn seal(
        manifest: Value,
        authority: &PublicIdentity,
        now: Timestamp,
        sign: impl FnOnce(&Value) -> Result<String>,
    ) -> Result<Value> {
        Self::validate(canonical(&manifest, MANIFEST_LIMIT)?, now)?;
        let envelope = json!({"signature":sign(&manifest)?,"manifest":manifest});
        verified(&envelope, authority)?;
        Ok(envelope)
    }

    fn validate(encoded: Vec<u8>, now: Timestamp) -> Result<Self> {
        let contract: Contract = serde_json::from_slice(&encoded).map_err(|_| invalid())?;
        let c = &contract;
        if c.kind != "mesh-plan"
            || c.format != FORMAT
            || c.expires > MAX_SAFE_INTEGER
            || c.expires <= now.get()
            || c.expires - now.get() > DAY
            || !(1..=4096).contains(&c.assignments.len())
            || !(1..=16).contains(&c.regions.len())
            || !name(&c.round.id)
            || !name(&c.expert.id)
            || c.round.expert != c.expert.id
            || c.round.parent != c.expert.checkpoint.hash
            || c.round.frozen != c.expert.checkpoint.frozen
            || c.round.schema != c.expert.schema_sha256
            || !(c.max_norm > 0. && c.max_norm <= 1024.)
        {
            return Err(invalid());
        }
        let mut regions = BTreeSet::new();
        for r in &c.regions {
            if !name(&r.id) || !regions.insert(&r.id) {
                return Err(invalid());
            }
            PublicIdentity::from_spki_b64(&r.public_key)?;
        }
        let mut ids = BTreeSet::new();
        let mut devices = BTreeSet::new();
        let mut total = 0u64;
        for a in &c.assignments {
            if !name(&a.id)
                || !name(&a.device)
                || !ids.insert(&a.id)
                || !devices.insert(&a.device)
                || !regions.contains(&a.group)
                || a.tokens == 0
            {
                return Err(invalid());
            }
            total = total
                .checked_add(a.tokens)
                .filter(|s| *s <= MAX_SAFE_INTEGER)
                .ok_or_else(invalid)?;
        }
        let mut layout = BTreeMap::new();
        let mut bytes = 0usize;
        for t in c.expert.tensors.iter().filter(|t| t.trainable) {
            if t.dtype != "F32" || t.shape.is_empty() {
                return Err(invalid());
            }
            let size = t
                .shape
                .iter()
                .try_fold(1usize, |size, n| {
                    usize::try_from(*n)
                        .ok()
                        .filter(|n| *n > 0)
                        .and_then(|n| size.checked_mul(n))
                })
                .ok_or_else(invalid)?;
            bytes = size
                .checked_mul(8)
                .and_then(|n| bytes.checked_add(n))
                .filter(|n| *n <= MAX_BYTES)
                .ok_or_else(invalid)?;
            if layout.insert(t.name.clone(), size).is_some() {
                return Err(invalid());
            }
        }
        if bytes == 0 {
            return Err(invalid());
        }
        Ok(Self {
            contract,
            digest: sha256(&encoded),
            layout,
            bytes,
        })
    }

    fn current(&self, now: Timestamp) -> Result<()> {
        if now.get() >= self.contract.expires || self.contract.expires - now.get() > DAY {
            return Err(invalid());
        }
        Ok(())
    }

    fn request<'a>(
        &'a self,
        base: &'a [u8],
        assignments: &'a [experts::Assignment],
        previous: Option<&'a experts::OptimizerState>,
    ) -> experts::Request<'a> {
        experts::Request {
            expert: &self.contract.expert,
            round: &self.contract.round,
            base,
            assignments,
            previous,
            max_norm: self.contract.max_norm,
        }
    }

    /// The regional authority may sign only the computed, bounded contribution of its authorized devices.
    pub fn collect(
        &self,
        region: &str,
        authority: &PublicIdentity,
        base: &[u8],
        updates: Vec<experts::Update<'_>>,
        now: Timestamp,
        sign: impl FnOnce(&Value) -> Result<String>,
    ) -> Result<Bundle> {
        self.current(now)?;
        let registered = self
            .contract
            .regions
            .iter()
            .find(|r| r.id == region)
            .ok_or_else(|| error(ErrorCode::ForbiddenScope, "unknown region"))?;
        if authority.spki_base64()? != registered.public_key {
            return Err(error(ErrorCode::ForbiddenScope, "regional signer differs"));
        }
        let authorized: Vec<_> = self
            .contract
            .assignments
            .iter()
            .filter(|a| a.group == region)
            .cloned()
            .collect();
        let mut reduced =
            experts::regional_sums(self.request(base, &authorized, None), updates, region)?;
        let mut bytes = Vec::with_capacity(self.bytes);
        for (key, length) in &self.layout {
            let values = reduced
                .sums
                .remove(key)
                .filter(|v| v.len() == *length)
                .ok_or_else(invalid)?;
            for value in values {
                if !value.is_finite() {
                    return Err(error(ErrorCode::Nonfinite, "regional sum is nonfinite"));
                }
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        reduced.updates.sort();
        let manifest = json!({"format":FORMAT,"kind":"mesh-regional-sums","plan_sha256":self.digest,"region":region,"updates":reduced.updates,
            "tokens":reduced.tokens,"sha256":sha256(&bytes),"bytes":bytes.len()});
        let envelope = json!({"signature":sign(&manifest)?,"manifest":manifest});
        verified(&envelope, authority)?;
        Ok(Bundle { envelope, bytes })
    }

    pub fn merge(
        &self,
        base: &[u8],
        previous: Option<&experts::OptimizerState>,
        bundles: &[Bundle],
        now: Timestamp,
    ) -> Result<experts::Aggregated> {
        self.current(now)?;
        if bundles.is_empty() || bundles.len() > self.contract.regions.len() {
            return Err(invalid());
        }
        let mut partials = Vec::with_capacity(bundles.len());
        for bundle in bundles {
            let region = bundle.envelope["manifest"]["region"]
                .as_str()
                .ok_or_else(invalid)?;
            let signer = self
                .contract
                .regions
                .iter()
                .find(|r| r.id == region)
                .ok_or_else(|| error(ErrorCode::ForbiddenScope, "unknown regional signer"))?;
            let raw = verified(
                &bundle.envelope,
                &PublicIdentity::from_spki_b64(&signer.public_key)?,
            )?;
            let m: Value = serde_json::from_slice(&raw).map_err(|_| invalid())?;
            if m["kind"] != "mesh-regional-sums"
                || m["plan_sha256"] != json!(self.digest)
                || m["bytes"] != bundle.bytes.len()
            {
                return Err(error(
                    ErrorCode::Stale,
                    "regional report belongs to a different plan",
                ));
            }
            if bundle.bytes.len() != self.bytes || m["sha256"] != json!(sha256(&bundle.bytes)) {
                return Err(error(
                    ErrorCode::HashMismatch,
                    "regional tensor payload differs",
                ));
            }
            let mut raw = bundle.bytes.as_chunks::<8>().0.iter();
            let mut sums = BTreeMap::new();
            for (name, size) in &self.layout {
                let values: Vec<_> = raw
                    .by_ref()
                    .take(*size)
                    .map(|v| f64::from_le_bytes(*v))
                    .collect();
                if values.iter().any(|n| !n.is_finite()) {
                    return Err(error(ErrorCode::Nonfinite, "regional sum is nonfinite"));
                }
                sums.insert(name.clone(), values);
            }
            let ids = serde_json::from_value(m["updates"].clone()).map_err(|_| invalid())?;
            partials.push(experts::PartialReduction {
                region: region.to_owned(),
                sums,
                tokens: m["tokens"].as_u64().ok_or_else(invalid)?,
                updates: ids,
            });
        }
        experts::reduce_regions(
            self.request(base, &self.contract.assignments, previous),
            partials,
        )
    }
}
