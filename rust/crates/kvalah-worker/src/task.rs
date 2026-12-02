use kvalah_core::{DeviceId, ErrorCode, KvalahError, Result, Sha256Digest};
use kvalah_protocol::{
    canonical::Limits,
    dto::ComputeAssignment,
    hash::{hash_json, sha256},
    legacy::{TEST_PROFILE, test_schema_digest, test_tensor_specs},
    signing::verify_signed_json,
    tensors::{Layout, verify_file},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Cursor;

pub(crate) const ARTIFACT_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub(crate) struct Fields {
    project_id: String,
    run_id: String,
    model_profile: String,
    model_variant_id: String,
    row_ids: Vec<String>,
    pub base_adapter_bytes: u64,
    pub dataset_shard_bytes: u64,
    mask_checksum: Sha256Digest,
    config_hash: Sha256Digest,
    optimizer_hash: Sha256Digest,
    pub local_steps: u64,
    batch_size: u64,
    grad_accum: u64,
    pub max_length: u16,
    optimizer: Value,
    rank: u64,
    alpha: u64,
    update_kind: String,
    pub lease_ttl_seconds: u64,
}

pub(crate) struct Task {
    pub manifest: ComputeAssignment,
    pub fields: Fields,
    pub verified: Value,
    pub signature: String,
}

fn error(code: ErrorCode, message: &'static str) -> KvalahError {
    KvalahError::new(code, message)
}

pub(crate) fn json_digest(value: &Value) -> Result<Sha256Digest> {
    let bytes =
        serde_json::to_vec(value).map_err(|_| error(ErrorCode::InvalidSchema, "invalid JSON"))?;
    hash_json(&bytes, Limits::default())
}

impl Task {
    pub fn verify(
        raw: Value,
        signature: &str,
        project: &str,
        device: &DeviceId,
        coordinator: &str,
    ) -> Result<Self> {
        let bytes = serde_json::to_vec(&raw)
            .map_err(|_| error(ErrorCode::InvalidSchema, "invalid task object"))?;
        verify_signed_json(coordinator, &bytes, signature, Limits::default())?;
        let manifest: ComputeAssignment = serde_json::from_slice(&bytes)
            .map_err(|_| error(ErrorCode::InvalidSchema, "invalid task envelope"))?;
        let fields: Fields = serde_json::from_slice(&bytes)
            .map_err(|_| error(ErrorCode::InvalidSchema, "invalid legacy assignment fields"))?;
        if &manifest.device_id != device || fields.project_id != project {
            return Err(error(
                ErrorCode::NotOwner,
                "assignment is for another registration",
            ));
        }
        if raw["protocol_version"] != "2.0"
            || manifest.task_type != "ffa_lora_sft"
            || fields.update_kind != "absolute_b"
        {
            return Err(error(
                ErrorCode::UnsupportedProtocol,
                "unsupported assignment",
            ));
        }
        if fields.model_profile != TEST_PROFILE
            || fields.model_variant_id != "mock"
            || !raw["model_files_digest"].is_null()
        {
            return Err(error(
                ErrorCode::ForbiddenScope,
                "assignment lies outside the mock profile",
            ));
        }
        let task_id_valid = manifest
            .task_id
            .as_str()
            .strip_prefix("task-")
            .is_some_and(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            });
        let lease_valid = manifest.lease_id.strip_prefix("lease-").is_some_and(|id| {
            id.len() == 24
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !task_id_valid
            || !lease_valid
            || manifest.lease_expires_at.get() > manifest.round_deadline_at.get()
            || !(30..=900).contains(&fields.lease_ttl_seconds)
            || fields.rank != 4
            || fields.alpha != 8
            || manifest.schema_hash != test_schema_digest()?
            || fields.batch_size != 1
            || !(1..=200).contains(&fields.local_steps)
            || !(1..=16).contains(&fields.grad_accum)
            || !matches!(fields.max_length, 256 | 512)
            || fields.row_ids.len() as u64 != fields.local_steps * fields.grad_accum
            || fields.run_id.is_empty()
            || fields.run_id.len() > 128
            || manifest.expected_supervised_tokens.get() == 0
            || [fields.base_adapter_bytes, fields.dataset_shard_bytes]
                .into_iter()
                .any(|bytes| !(1..=ARTIFACT_LIMIT).contains(&bytes))
            || json_digest(&fields.optimizer)? != fields.optimizer_hash
        {
            return Err(error(
                ErrorCode::InvalidSchema,
                "assignment differs from the supported local profile",
            ));
        }
        Ok(Self {
            manifest,
            fields,
            verified: raw,
            signature: signature.into(),
        })
    }

    pub fn check_inputs(&self, base: &[u8], shard: &[u8]) -> Result<()> {
        if base.len() as u64 != self.fields.base_adapter_bytes
            || shard.len() as u64 != self.fields.dataset_shard_bytes
            || sha256(shard) != self.manifest.dataset_shard_hash.0
        {
            return Err(error(
                ErrorCode::HashMismatch,
                "downloaded inputs differ from the task",
            ));
        }
        let checked = verify_file(
            &mut Cursor::new(base),
            base.len() as u64,
            Layout::Legacy,
            Some(&test_tensor_specs(true)),
        )?;
        if checked.sha256 != self.manifest.base_adapter_hash.0 {
            return Err(error(
                ErrorCode::HashMismatch,
                "checkpoint hash differs from the task",
            ));
        }
        if checked.frozen != self.manifest.frozen_a_hash {
            return Err(error(
                ErrorCode::FrozenAChanged,
                "frozen checkpoint differs from the task",
            ));
        }
        #[derive(Deserialize)]
        struct Row {
            id: String,
            input_ids: Vec<u32>,
            target_mask: Vec<Value>,
        }
        #[derive(Deserialize)]
        struct Shard {
            rows: Vec<Row>,
        }
        let rows = serde_json::from_slice::<Shard>(shard)
            .map_err(|_| error(ErrorCode::DatasetInvalid, "invalid assignment rows"))?
            .rows;
        if !rows.iter().map(|r| &r.id).eq(self.fields.row_ids.iter()) {
            return Err(error(
                ErrorCode::HashMismatch,
                "assignment row identities differ",
            ));
        }
        let mut tokens = 0;
        let mut masks = Vec::with_capacity(rows.len());
        for row in rows {
            let mask = row.target_mask;
            if mask.len() != row.input_ids.len()
                || !(2..=usize::from(self.fields.max_length)).contains(&mask.len())
                || mask[0] != 0 && mask[0] != false
            {
                return Err(error(
                    ErrorCode::DatasetInvalid,
                    "invalid row length or first target position",
                ));
            }
            let mut count = 0;
            for flag in &mask[1..] {
                match (flag.as_bool(), flag.as_u64()) {
                    (Some(true), _) | (_, Some(1)) => count += 1,
                    (Some(false), _) | (_, Some(0)) => (),
                    _ => {
                        return Err(error(
                            ErrorCode::DatasetInvalid,
                            "invalid target mask entry",
                        ));
                    }
                }
            }
            if count == 0 {
                return Err(error(
                    ErrorCode::NoTargetTokens,
                    "assignment row has no targets",
                ));
            }
            tokens += count;
            masks.push(mask);
        }
        if json_digest(&json!(masks))? != self.fields.mask_checksum {
            return Err(error(
                ErrorCode::HashMismatch,
                "assignment mask digest differs",
            ));
        }
        if tokens != self.manifest.expected_supervised_tokens.get() {
            return Err(error(
                ErrorCode::TokenMismatch,
                "assignment target count differs",
            ));
        }
        Ok(())
    }

    pub fn sidecar_task(&self) -> Value {
        json!({
            "task_id":self.manifest.task_id,"lease_id":self.manifest.lease_id,"run_id":self.fields.run_id,
            "round":self.manifest.round,"round_attempt":self.manifest.round_attempt,
            "dataset_shard_hash":self.manifest.dataset_shard_hash,"mask_checksum":self.fields.mask_checksum,
            "model_files_digest":null,"local_steps":self.fields.local_steps,"grad_accum":self.fields.grad_accum,
            "max_length":self.fields.max_length,"optimizer":self.fields.optimizer,"rank":4,"alpha":8,
            "profile":TEST_PROFILE,"layers":2,"targets":{"q_proj":[64,64],"v_proj":[64,32]},
            "expected_supervised_tokens":self.manifest.expected_supervised_tokens,
            "base_adapter_hash":self.manifest.base_adapter_hash,"frozen_A_hash":self.manifest.frozen_a_hash,
        })
    }

    pub fn result_meta(&self, output: &Value, payload: &[u8], at: u64) -> Result<Value> {
        let checked = verify_file(
            &mut Cursor::new(payload),
            payload.len() as u64,
            Layout::Legacy,
            Some(&test_tensor_specs(false)),
        )?;
        if output["steps"] != self.fields.local_steps
            || output["supervised_tokens"] != self.manifest.expected_supervised_tokens.get()
            || output["a_unchanged"] != true
        {
            return Err(error(
                ErrorCode::InvalidSchema,
                "incomplete or inconsistent Sidecar result",
            ));
        }
        let key = sha256(
            format!(
                "kc2-update|{}|{}|{}",
                self.manifest.task_id, self.manifest.lease_id, checked.sha256
            )
            .as_bytes(),
        );
        Ok(json!({
            "key":key,"task":self.verified,"signature":self.signature,"created_at":at,"state":"pending",
            "payload_sha256":checked.sha256,"bytes":payload.len(),"attempts":0,
            "meta":{"steps":self.fields.local_steps,"supervised_tokens":self.manifest.expected_supervised_tokens,
                    "timing":output["timing"],"backend":"mock","runtime_version":output["runtime_version"]},
        }))
    }

    pub fn declaration(&self, entry: &Value, session: &str) -> Value {
        json!({
            "task_id":self.manifest.task_id,"lease_id":self.manifest.lease_id,"session_id":session,
            "experiment_id":self.manifest.experiment_id,"run_id":self.fields.run_id,"round":self.manifest.round,
            "base_adapter_hash":self.manifest.base_adapter_hash,"schema_hash":self.manifest.schema_hash,
            "config_hash":self.fields.config_hash,"dataset_shard_hash":self.manifest.dataset_shard_hash,
            "model_variant_id":self.fields.model_variant_id,"idempotency_key":entry["key"],
            "payload_sha256":entry["payload_sha256"],"bytes":entry["bytes"],"update_kind":"absolute_b",
            "steps":self.fields.local_steps,"supervised_tokens":self.manifest.expected_supervised_tokens,
            "runtime_version":entry["meta"]["runtime_version"],"backend":"mock","timing":entry["meta"]["timing"],
        })
    }
}
