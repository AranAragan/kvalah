use crate::{canonical, error, evaluation::runtime_evidence};
use kvalah_core::{ErrorCode, MAX_SAFE_INTEGER, Result, Sha256Digest};
use kvalah_protocol::hash::sha256;
use kvalah_security::{EnvelopeKind, PublicIdentity, verify_envelope};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

const ENVELOPE: usize = 64 * 1024;
const STEP_BATCH: usize = 32;
const METRICS: [&str; 11] = [
    "compute_ms",
    "download_ms",
    "wall_ms",
    "model_load_ms",
    "peak_allocated_bytes",
    "peak_reserved_bytes",
    "mlx_peak_bytes",
    "physical_footprint_bytes",
    "grad_norm_before_clip",
    "grad_norm_after_clip",
    "optimizer_state_bytes",
];

fn measured(value: &Value) -> Value {
    Value::Object(
        METRICS
            .into_iter()
            .filter_map(|name| {
                value
                    .get(name)
                    .filter(|v| {
                        v.as_f64()
                            .is_some_and(|n| (0.0..=MAX_SAFE_INTEGER as f64).contains(&n))
                    })
                    .map(|v| (name.into(), v.clone()))
            })
            .collect::<Map<_, _>>(),
    )
}

fn text(value: &Value) -> Result<String> {
    String::from_utf8(canonical(value, ENVELOPE)?)
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid training evidence"))
}

fn step(input: &Value, limit: u64, tokens: u64) -> Result<(u64, Value)> {
    let invalid = || error(ErrorCode::InvalidSchema, "invalid Fusion step observation");
    let step = input["step"]
        .as_u64()
        .filter(|n| (1..=limit).contains(n))
        .ok_or_else(invalid)?;
    if input["loss"]
        .as_f64()
        .is_none_or(|n| !n.is_finite() || n < 0.0)
        || input["supervised_tokens"]
            .as_u64()
            .is_none_or(|n| !(1..=tokens).contains(&n))
    {
        return Err(invalid());
    }
    let mut record = measured(input);
    record["step"] = json!(step);
    record["loss"] = input["loss"].clone();
    record["supervised_tokens"] = input["supervised_tokens"].clone();
    Ok((step, record))
}

/// Called inside the same transaction that records the monotonic lease progress.
pub fn receive_steps(tx: &Connection, manifest: &Value, batch: &Value) -> Result<Vec<u64>> {
    use kvalah_storage::sql_error;
    let id = manifest["id"]
        .as_str()
        .ok_or_else(|| error(ErrorCode::InvalidSchema, "missing training identity"))?;
    let limit = manifest["training"]["local_steps"]
        .as_u64()
        .ok_or_else(|| error(ErrorCode::InvalidSchema, "missing local step cap"))?;
    let tokens = manifest["expected_tokens"]
        .as_u64()
        .ok_or_else(|| error(ErrorCode::InvalidSchema, "missing supervised token cap"))?;
    let batch = batch
        .as_array()
        .filter(|v| v.len() <= STEP_BATCH)
        .ok_or_else(|| error(ErrorCode::InvalidSchema, "invalid training step batch"))?;
    let mut acks = Vec::with_capacity(batch.len());
    for input in batch {
        let (step, record) = step(input, limit, tokens)?;
        let record = text(&record)?;
        let old: Option<String> = tx
            .query_row(
                "SELECT record FROM fusion_step_telemetry_v1 WHERE assignment=? AND step=?",
                params![id, step],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_error)?;
        match old {
            Some(old) => {
                let saved: Value = serde_json::from_str(&old).map_err(|_| {
                    error(
                        ErrorCode::HashMismatch,
                        "stored training observation is corrupt",
                    )
                })?;
                if text(&saved)? != record {
                    return Err(error(
                        ErrorCode::DuplicateDifferent,
                        "completed step evidence has changed",
                    ));
                }
            }
            None => {
                tx.execute(
                    "INSERT INTO fusion_step_telemetry_v1 VALUES (?,?,?)",
                    params![id, step, record],
                )
                .map_err(sql_error)?;
            }
        }
        acks.push(step);
    }
    Ok(acks)
}

pub struct TrainingReceipt {
    id: String,
    digest: Sha256Digest,
    envelope: String,
    original_wire: Option<Vec<u8>>,
}

impl TrainingReceipt {
    pub fn digest(&self) -> Sha256Digest {
        self.digest
    }

    /// Complete transaction partners use the verified receipt, including its
    /// original signed values. ACK retries never replace these bytes.
    pub fn persist(self, tx: &Connection, key: &str) -> Result<()> {
        use kvalah_storage::sql_error;
        let previous: Option<String> = tx
            .query_row(
                "SELECT sha256 FROM fusion_training_receipts_v1 WHERE assignment=?",
                [&self.id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_error)?;
        if let Some(existing) = previous {
            return if existing == self.digest.to_string() {
                Ok(())
            } else {
                Err(error(
                    ErrorCode::DuplicateDifferent,
                    "training receipt differs",
                ))
            };
        }
        tx.execute(
            "INSERT INTO fusion_training_receipts_v1 VALUES (?,?,?,?)",
            params![self.id, self.digest.to_string(), self.envelope, key],
        )
        .map_err(sql_error)?;
        if let Some(wire) = self.original_wire {
            tx.execute("INSERT INTO kvalah_rust_fusion_receipt_bytes_v1(assignment,wire_sha256,envelope) VALUES (?,?,?)",
                params![self.id,sha256(&wire).to_string(),wire]).map_err(sql_error)?;
        }
        Ok(())
    }
}

pub fn verify_wire_receipt(
    manifest: &Value,
    bytes: &[u8],
    worker: &PublicIdentity,
    sha: Sha256Digest,
    tokens: u64,
) -> Result<TrainingReceipt> {
    let checked = kvalah_protocol::canonical::canonical_json(
        bytes,
        kvalah_protocol::canonical::Limits {
            input_bytes: ENVELOPE,
            output_bytes: ENVELOPE,
            ..Default::default()
        },
    )?;
    let value: Value = serde_json::from_slice(&checked)
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid raw training receipt"))?;
    let mut receipt = verify_receipt(manifest, &value, worker, sha, tokens)?;
    receipt.original_wire = Some(bytes.to_vec());
    Ok(receipt)
}

/// Sign a measured outcome only after verifying the Coordinator's unexpired assignment and the loaded runtime.
pub fn sign_receipt(
    envelope: &[u8],
    authority: &PublicIdentity,
    key: &(impl kvalah_security::SecretStore + ?Sized),
    now: kvalah_core::Timestamp,
    output: Sha256Digest,
    record: &Value,
) -> Result<Value> {
    let proof = verify_envelope(envelope, authority)?;
    let f: Value = serde_json::from_slice(proof.canonical_payload())
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid training manifest"))?;
    if proof.kind() != &EnvelopeKind::Manifest
        || f["kind"] != "worker-task"
        || f["expires"].as_u64().is_none_or(|n| n <= now.get())
    {
        return Err(error(
            ErrorCode::ForbiddenScope,
            "training assignment unavailable for signing",
        ));
    }
    let bytes = canonical(record, ENVELOPE)?;
    let typed = kvalah_security::WorkerRecord::training(&bytes)?;
    let tokens = f["expected_tokens"]
        .as_u64()
        .ok_or_else(|| error(ErrorCode::TokenMismatch, "missing assignment token count"))?;
    validate_record(&f, record, output, tokens)?;
    Ok(json!({"record":record,"signature":key.sign_record(&typed)?}))
}

pub fn verify_receipt(
    manifest: &Value,
    envelope: &Value,
    worker: &PublicIdentity,
    sha: Sha256Digest,
    tokens: u64,
) -> Result<TrainingReceipt> {
    let raw = canonical(envelope, ENVELOPE)?;
    let trusted = verify_envelope(&raw, worker)?;
    if trusted.kind() != &EnvelopeKind::Record {
        return Err(error(
            ErrorCode::BadSignature,
            "expected a signed training receipt",
        ));
    }
    let r: Value = serde_json::from_slice(trusted.canonical_payload())
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid training receipt"))?;
    let id = validate_record(manifest, &r, sha, tokens)?;
    Ok(TrainingReceipt {
        id: id.to_owned(),
        digest: sha256(&raw),
        envelope: String::from_utf8(raw)
            .map_err(|_| error(ErrorCode::InvalidSchema, "invalid receipt encoding"))?,
        original_wire: None,
    })
}

fn validate_record<'a>(
    manifest: &'a Value,
    r: &Value,
    sha: Sha256Digest,
    tokens: u64,
) -> Result<&'a str> {
    let invalid = || {
        error(
            ErrorCode::InvalidSchema,
            "training receipt differs from its lease",
        )
    };
    let id = manifest["id"].as_str().ok_or_else(invalid)?;
    let train = manifest["artifacts"]
        .as_array()
        .and_then(|v| v.iter().find(|a| a["kind"] == "train"))
        .ok_or_else(invalid)?;
    if r["format"] != "kvalah-fusion-training-receipt/1"
        || r["assignment_id"] != id
        || r["device_id"] != manifest["device"]
        || r["parent_sha256"] != manifest["parent"]
        || r["train_sha256"] != train["sha256"]
        || r["round_contract_sha256"] != manifest["round_contract_sha256"]
        || r["update_sha256"] != json!(sha)
        || r["supervised_tokens"] != tokens
        || manifest["expected_tokens"] != tokens
        || r["steps"] != manifest["training"]["local_steps"]
        || r["status"] != "UPDATE_READY"
        || r["frozen_unchanged"] != true
        || !r["metrics"].is_object()
        || canonical(&r["metrics"], ENVELOPE)? != canonical(&measured(&r["metrics"]), ENVELOPE)?
        || r["governor_events"].as_array().is_none_or(|events| {
            events.len() > 128
                || events.iter().any(|e| {
                    !matches!(e["kind"].as_str(), Some("paused" | "resumed" | "throttled"))
                        || e["reason"]
                            .as_str()
                            .is_none_or(|s| s.encode_utf16().count() > 100)
                        || e["at_ms"]
                            .as_f64()
                            .is_none_or(|t| !t.is_finite() || t < 0.0)
                })
        })
    {
        return Err(invalid());
    }
    let loaded = runtime_evidence(&r["runtime"]);
    if loaded.is_none() || loaded != runtime_evidence(&manifest["runtime_evidence"]) {
        return Err(error(
            ErrorCode::RuntimeMismatch,
            "loaded training runtime differs from assignment",
        ));
    }
    Ok(id)
}
