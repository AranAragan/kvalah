use crate::{canonical, error, evaluation::Assessment};
use kvalah_core::{ErrorCode, MAX_SAFE_INTEGER, Result, Sha256Digest, Timestamp, TrainCursor};
use kvalah_protocol::{
    hash::sha256,
    tensors::{Layout, TensorSpec, verify_file},
};
use kvalah_security::{EnvelopeKind, PublicIdentity, verify_envelope};
use kvalah_storage::{Artifact, Storage, Store, StreamLayout, sql_error};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs::File, io::Cursor};

const SPEC_LIMIT: usize = 4 * 1024 * 1024;
const BUFFER_LIMIT: u64 = 64 * 1024 * 1024;
const FILE_LIMIT: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExpertKind {
    FfaLora,
    Lora,
    Ffn,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WeightStorage {
    #[default]
    Buffer,
    File,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalOptimizer {
    Sgd,
    Adamw,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Base {
    pub revision: String,
    pub backbone_sha256: Sha256Digest,
    pub tokenizer_sha256: Sha256Digest,
    pub architecture_sha256: Sha256Digest,
    pub layers: u64,
    pub width: u64,
    pub parameters: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Training {
    pub optimizer: LocalOptimizer,
    pub lr: f64,
    pub local_steps: u64,
    pub grad_accum: u64,
    pub clip: f64,
}

#[derive(Debug, Deserialize)]
pub struct TensorInput {
    name: String,
    shape: Vec<u64>,
    dtype: String,
    trainable: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct SpecInput {
    pub key: String,
    pub name: String,
    pub domain: String,
    pub kind: ExpertKind,
    pub base: Base,
    pub layers: Vec<u64>,
    pub tensors: Vec<TensorInput>,
    pub license: String,
    pub dataset_sha256: Sha256Digest,
    pub runtimes: Option<Vec<String>>,
    pub quantization: Option<String>,
    pub rank: Option<u64>,
    pub alpha: Option<f64>,
    pub training: Training,
    #[serde(default)]
    pub storage: WeightStorage,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Spec {
    pub key: String,
    pub name: String,
    pub domain: String,
    pub kind: ExpertKind,
    pub base: Base,
    pub layers: Vec<u64>,
    pub tensors: Vec<TensorSpec>,
    pub license: String,
    pub dataset_sha256: Sha256Digest,
    pub runtimes: Vec<String>,
    pub quantization: String,
    pub rank: Option<u64>,
    pub alpha: Option<f64>,
    pub training: Training,
    pub parameters: u64,
    pub bytes: u64,
    pub storage: WeightStorage,
    pub schema_sha256: Sha256Digest,
}

fn text(input: &str, max: usize) -> bool {
    input.encode_utf16().count() <= max && !input.trim().is_empty()
}

fn safe_component(word: &str) -> bool {
    !word.is_empty()
        && !matches!(word, "constructor" | "prototype" | "__proto__")
        && word.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

pub fn normalize(mut value: SpecInput) -> Result<Spec> {
    let invalid = || error(ErrorCode::InvalidSchema, "invalid Expert Fusion definition");
    let base = &value.base;
    if value.key.len() > 48
        || !value
            .key
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_lowercase)
        || !safe_component(&value.key)
        || value.key.bytes().any(|b| b.is_ascii_uppercase())
        || !text(&value.name, 80)
        || !text(&value.domain, 80)
        || !text(&value.license, 120)
        || !(1..=128).contains(&base.revision.len())
        || !base
            .revision
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        || !(1..=1024).contains(&base.layers)
        || !(1..=32768).contains(&base.width)
        || !(1..=MAX_SAFE_INTEGER).contains(&base.parameters)
        || value.layers.is_empty()
        || value.layers.iter().any(|n| *n >= base.layers)
        || !(1..=8192).contains(&value.tensors.len())
    {
        return Err(invalid());
    }
    value.layers.sort_unstable();
    value.layers.dedup();
    let mut bytes = 0_u128;
    let mut tensors = Vec::with_capacity(value.tensors.len());
    for input in value.tensors {
        let mut parts = input.name.split('.');
        let routed = matches!(parts.next(), Some("layers" | "blocks"))
            && parts
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .is_some_and(|layer| value.layers.binary_search(&layer).is_ok())
            && parts.next().is_some();
        if !routed
            || input.name.len() > 256
            || !input.name.split('.').all(safe_component)
            || input.dtype != "F32"
            || !(1..=4).contains(&input.shape.len())
            || input.shape.iter().any(|n| !(1..=65536).contains(n))
        {
            return Err(invalid());
        }
        bytes += 4 * input.shape.iter().map(|&n| u128::from(n)).product::<u128>();
        let frozen = value.kind == ExpertKind::FfaLora && input.name.ends_with(".A");
        tensors.push(TensorSpec {
            name: input.name,
            shape: input.shape,
            dtype: input.dtype,
            trainable: !frozen && input.trainable != Some(false),
        });
    }
    tensors.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    let limit = match value.storage {
        WeightStorage::Buffer => BUFFER_LIMIT,
        WeightStorage::File => FILE_LIMIT,
    };
    if bytes > u128::from(limit)
        || tensors.windows(2).any(|pair| pair[0].name == pair[1].name)
        || !tensors.iter().any(|t| t.trainable)
    {
        return Err(invalid());
    }
    let (rank, alpha) = match value.kind {
        ExpertKind::Ffn => (None, None),
        _ => {
            let rank = value
                .rank
                .filter(|r| (1..=512).contains(r))
                .ok_or_else(invalid)?;
            let alpha = value
                .alpha
                .filter(|a| *a > 0.0 && *a <= 1024.0)
                .ok_or_else(invalid)?;
            let names: BTreeSet<_> = tensors.iter().map(|t| &t.name).collect();
            for spec in &tensors {
                let (prefix, tag) = spec.name.rsplit_once('.').ok_or_else(invalid)?;
                let (dimension, partner, trainable) = match tag {
                    "A" => (0, "B", value.kind == ExpertKind::Lora),
                    "B" => (1, "A", true),
                    _ => return Err(invalid()),
                };
                if spec.shape.len() != 2
                    || spec.shape[dimension] != rank
                    || !names.contains(&format!("{prefix}.{partner}"))
                    || spec.trainable != trainable
                {
                    return Err(invalid());
                }
            }
            (Some(rank), Some(alpha))
        }
    };
    let mut runtimes = value.runtimes.unwrap_or_else(|| vec!["torch-cpu".into()]);
    let t = &value.training;
    let valid_runtimes = !runtimes.is_empty()
        && runtimes
            .iter()
            .all(|r| matches!(r.as_str(), "torch-cpu" | "cuda-nf4" | "mlx"));
    let valid_training = t.lr > 0.0
        && t.lr <= 1.0
        && (1..=10000).contains(&t.local_steps)
        && (1..=1024).contains(&t.grad_accum)
        && t.clip.is_finite()
        && t.clip > 0.0;
    if !(valid_runtimes && valid_training) {
        return Err(invalid());
    }
    runtimes.sort_unstable();
    runtimes.dedup();
    let quantization = value.quantization.unwrap_or_else(|| "fp32".into());
    let quantization =
        String::from_utf16_lossy(&quantization.encode_utf16().take(32).collect::<Vec<_>>());
    let schema_sha256 = sha256(&canonical(&tensors, SPEC_LIMIT)?);
    Ok(Spec {
        key: value.key,
        name: value.name.trim().into(),
        domain: value.domain.trim().into(),
        kind: value.kind,
        base: value.base,
        layers: value.layers,
        tensors,
        license: value.license.trim().into(),
        dataset_sha256: value.dataset_sha256,
        runtimes,
        quantization,
        rank,
        alpha,
        training: value.training,
        parameters: bytes as u64 / 4,
        bytes: bytes as u64,
        storage: value.storage,
        schema_sha256,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Status {
    Created,
    Provisioning,
    Ready,
    Training,
    Paused,
    Aggregating,
    Evaluating,
    Validated,
    Integrating,
    Published,
    Rejected,
    Archived,
}

impl Status {
    fn next(self) -> &'static [Self] {
        use Status::*;
        match self {
            Created => &[Provisioning, Archived],
            Provisioning => &[Ready, Paused, Rejected],
            Ready => &[Training, Evaluating, Archived],
            Training => &[Paused, Aggregating, Evaluating, Rejected],
            Paused => &[Provisioning, Training, Rejected, Archived],
            Aggregating => &[Ready, Evaluating, Rejected],
            Evaluating => &[Validated, Rejected],
            Validated => &[Training, Integrating, Evaluating, Archived],
            Integrating => &[Published, Rejected, Validated],
            Published | Rejected => &[Training, Archived],
            Archived => &[],
        }
    }

    fn wire(self) -> &'static str {
        use Status::*;
        match self {
            Created => "CREATED",
            Provisioning => "PROVISIONING",
            Ready => "READY",
            Training => "TRAINING",
            Paused => "PAUSED",
            Aggregating => "AGGREGATING",
            Evaluating => "EVALUATING",
            Validated => "VALIDATED",
            Integrating => "INTEGRATING",
            Published => "PUBLISHED",
            Rejected => "REJECTED",
            Archived => "ARCHIVED",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Checkpoint {
    pub hash: Sha256Digest,
    pub parent: Option<Sha256Digest>,
    pub frozen: Sha256Digest,
    pub metrics: Value,
    pub created_at: Timestamp,
    pub assessment: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct ExpertVersion {
    #[serde(flatten)]
    pub spec: Spec,
    pub id: String,
    pub status: Status,
    pub version: u64,
    pub checkpoint: Option<Checkpoint>,
    pub branch: Option<Value>,
}

pub struct Registry {
    store: Storage,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CursorMode {
    #[default]
    Restart,
    Continue,
}

pub struct Fork {
    pub id: String,
    pub source_id: String,
    pub source_version: u64,
    pub key: String,
    pub name: String,
    pub training: Option<Training>,
    pub mode: CursorMode,
}

pub struct Append {
    pub expected_head: u64,
    pub parent_version: Option<u64>,
    pub metrics: Value,
    pub at: Timestamp,
}

struct Weight {
    artifact: Artifact,
    frozen: Sha256Digest,
    layout: Option<StreamLayout>,
}

impl Registry {
    pub fn new(store: Storage) -> Self {
        Self { store }
    }

    pub async fn get(&self, id: String, version: Option<u64>) -> Result<ExpertVersion> {
        self.store
            .read(Store::Fusion, move |db| find(db, &id, version))?
            .resolve()
            .await
    }

    pub async fn versions(&self, id: String) -> Result<Vec<Value>> {
        self.store
            .read(Store::Fusion, move |db| {
                find(db, &id, None)?;
                let mut query = db
                    .prepare("SELECT version FROM checkpoints WHERE expert=? ORDER BY version DESC")
                    .map_err(sql_error)?;
                let versions = query
                    .query_map([&id], |row| row.get::<_, u64>(0))
                    .map_err(sql_error)?;
                versions
                    .map(|version| version_history(db, &id, version.map_err(sql_error)?))
                    .collect()
            })?
            .resolve()
            .await
    }

    pub async fn compare(&self, id: String, left: u64, right: u64) -> Result<Value> {
        self.store
            .read(Store::Fusion, move |db| {
                let left = checkpoint_view(&find(db, &id, Some(left))?)?;
                let right = checkpoint_view(&find(db, &id, Some(right))?)?;
                let first = &left["assessment"];
                let last = &right["assessment"];
                let change = if first.is_object()
                    && last.is_object()
                    && first["dataset_sha256"] == last["dataset_sha256"]
                    && first["control_nll"] == last["control_nll"]
                {
                    first["candidate_nll"]
                        .as_f64()
                        .zip(last["candidate_nll"].as_f64())
                        .map(|(before, after)| after - before)
                } else {
                    None
                };
                Ok(
                    json!({"left":left,"right":right,"same_weights":left["hash"]==right["hash"],
                    "same_frozen":left["frozen"]==right["frozen"],"validation_nll_change":change}),
                )
            })?
            .resolve()
            .await
    }

    pub async fn test_evidence(&self, id: Sha256Digest) -> Result<Value> {
        self.store.read(Store::Fusion, move |db| {
            let (expert, version, bytes): (String, u64, String) = db.query_row(
                "SELECT expert,version,evidence FROM fusion_expert_test_measurements_v1 WHERE id=?",
                [id.to_string()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).optional().map_err(sql_error)?.ok_or_else(|| error(ErrorCode::NotFound, "held-out Test result not found"))?;
            let evidence: Value = decode(&bytes)?;
            if sha256(&canonical(&evidence, SPEC_LIMIT)?) != id {
                return Err(error(ErrorCode::HashMismatch, "held-out Test evidence digest changed"));
            }
            let lookup=if evidence["identity_scope"]=="rust-coordinator" {
                "SELECT value FROM settings WHERE key='kvalah_rust_signing_public'"
            }else{"SELECT json_extract(value,'$.publicKey') FROM settings WHERE key='signing'"};
            let public: String = db.query_row(lookup, [], |row| row.get(0))
                .optional().map_err(sql_error)?.ok_or_else(|| error(ErrorCode::ModelUnverified, "legacy Test evidence signing identity missing"))?;
            if evidence["format"] != "kvalah-fusion-local-test-evidence/1" || evidence["coordinator_signing_key"] != public {
                return Err(error(ErrorCode::BadSignature, "unexpected held-out Test signing identity"));
            }
            let key = PublicIdentity::from_spki_b64(&public)?;
            for member in ["assignment", "receipt"] {
                let checked = verify_envelope(&canonical(&evidence[member], SPEC_LIMIT)?, &key)?;
                if checked.kind() != &EnvelopeKind::Manifest {
                    return Err(error(ErrorCode::ForbiddenScope, "expected signed held-out Test manifest"));
                }
            }
            let assignment = &evidence["assignment"]["manifest"];
            let receipt = &evidence["receipt"]["manifest"];
            let measurement = &receipt["measurement"];
            let checkpoint = checkpoint_view(&find(db, &expert, Some(version))?)?;
            let assignment_hash = sha256(&canonical(&evidence["assignment"], SPEC_LIMIT)?);
            parse_digest(&assignment["rows_sha256"])?;
            if assignment["kind"] != "local-evaluation-only" || assignment["split"] != "test"
                || assignment["expert_id"] != expert || assignment["expert_version"] != version
                || assignment["checkpoint_sha256"] != checkpoint["hash"]
                || receipt["kind"] != "local-evaluation-receipt" || receipt["split"] != "test"
                || receipt["assignment_sha256"] != assignment_hash.to_string()
                || measurement["split"] != "test" || measurement["rows_sha256"] != assignment["rows_sha256"]
                || measurement["tokens"] != assignment["expected_tokens"]
                || measurement["tokens"].as_u64().is_none_or(|tokens| tokens == 0)
                || !measurement["nll"].as_f64().is_some_and(f64::is_finite)
            {
                return Err(error(ErrorCode::ForbiddenScope, "stored evidence does not describe this held-out checkpoint"));
            }
            Ok(evidence)
        })?.resolve().await
    }

    pub async fn register(
        &self,
        id: String,
        value: SpecInput,
        at: Timestamp,
    ) -> Result<ExpertVersion> {
        validate_id(&id)?;
        let spec = normalize(value)?;
        self.store
            .transaction(Store::Fusion, move |db| {
                register_row(db, &id, &spec, at)?;
                find(db, &id, None)
            })?
            .resolve()
            .await
    }

    pub async fn transition(
        &self,
        id: String,
        from: Status,
        to: Status,
        at: Timestamp,
    ) -> Result<ExpertVersion> {
        if from == Status::Evaluating
            || matches!(
                to,
                Status::Validated | Status::Published | Status::Integrating
            )
        {
            return Err(error(
                ErrorCode::ForbiddenScope,
                "validation and publication require signed evidence",
            ));
        }
        self.store
            .transaction(Store::Fusion, move |db| {
                change(db, &id, from, to, at)?;
                find(db, &id, None)
            })?
            .resolve()
            .await
    }

    pub async fn register_initialized(
        &self,
        id: String,
        spec: Spec,
        mut file: File,
        at: Timestamp,
    ) -> Result<ExpertVersion> {
        validate_id(&id)?;
        let weight = if spec.storage == WeightStorage::File {
            let weight = file_artifact(&mut file, &spec)?;
            self.store
                .publish_fusion_weight(weight.artifact, file)?
                .resolve()
                .await?;
            weight
        } else {
            use std::io::Read;
            let mut bytes = Vec::new();
            file.take(BUFFER_LIMIT + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| {
                    error(
                        ErrorCode::Unavailable,
                        "Initial checkpoint could not be read",
                    )
                })?;
            let weight = buffer_artifact(&bytes, &spec)?;
            self.store
                .publish_fusion(weight.artifact, Cursor::new(bytes))?
                .resolve()
                .await?;
            weight
        };
        self.store
            .transaction(Store::Fusion, move |db| {
                register_row(db, &id, &spec, at)?;
                change(db, &id, Status::Created, Status::Provisioning, at)?;
                remember_layout(db, &weight)?;
                append(
                    db,
                    &id,
                    1,
                    (weight.artifact.sha256, weight.frozen),
                    None,
                    json!({"kind":"canonical_init"}),
                    at,
                )?;
                change(db, &id, Status::Provisioning, Status::Ready, at)?;
                find(db, &id, None)
            })?
            .resolve()
            .await
    }

    pub async fn training_base(&self, id: String) -> Result<ExpertVersion> {
        self.store
            .read(Store::Fusion, move |db| training_base(db, &id))?
            .resolve()
            .await
    }

    pub async fn accepted_cursor(
        &self,
        id: String,
        version: Option<u64>,
    ) -> Result<Option<TrainCursor>> {
        self.store
            .read(Store::Fusion, move |db| {
                position(db, &find(db, &id, version)?)
            })?
            .resolve()
            .await
    }

    pub async fn open_checkpoint(&self, expert: &ExpertVersion) -> Result<File> {
        self.open_checkpoint_bounded(expert, u64::MAX).await
    }

    pub(crate) async fn open_checkpoint_bounded(
        &self,
        expert: &ExpertVersion,
        limit: u64,
    ) -> Result<File> {
        let cp = expert
            .checkpoint
            .as_ref()
            .ok_or_else(|| error(ErrorCode::Conflict, "expert has no initialized checkpoint"))?;
        let hash = cp.hash;
        let layout = self
            .store
            .read(Store::Fusion, move |db| weight_layout(db, hash))?
            .resolve()
            .await?;
        if let Some(layout) = layout {
            if layout.sha256 != hash {
                return Err(error(
                    ErrorCode::HashMismatch,
                    "stored checkpoint layout has a different identity",
                ));
            }
            if layout.bytes > limit {
                return Err(error(
                    ErrorCode::TooLarge,
                    "checkpoint exceeds its runtime limit",
                ));
            }
            self.store
                .fusion_weights()?
                .resolve()
                .await?
                .open_verified(Artifact {
                    sha256: hash,
                    bytes: layout.bytes,
                })
        } else {
            self.store
                .fusion_cas()?
                .resolve()
                .await?
                .open_digest(hash, BUFFER_LIMIT.min(limit))
        }
    }

    pub async fn export(
        &self,
        id: String,
        version: u64,
        sign: impl FnOnce(&Value) -> Result<String>,
    ) -> Result<(Value, File)> {
        let expert = self.get(id, Some(version)).await?;
        let file = self.open_checkpoint(&expert).await?;
        let manifest = json!({"format":"kvalah-expert-fusion/v1","kind":"expert","expert":expert});
        let signature = sign(&manifest)?;
        Ok((json!({"manifest":manifest,"signature":signature}), file))
    }

    pub async fn fork(&self, fork: Fork, at: Timestamp) -> Result<ExpertVersion> {
        validate_id(&fork.id)?;
        let source = self
            .get(fork.source_id.clone(), Some(fork.source_version))
            .await?;
        let file = self.open_checkpoint(&source).await?;
        let source_hash = source.checkpoint.as_ref().expect("opened checkpoint").hash;
        drop(file);
        self.store.transaction(Store::Fusion, move |db| {
            let source = find(db, &fork.source_id, Some(fork.source_version))?;
            let cp = source.checkpoint.as_ref().filter(|cp| cp.hash == source_hash).ok_or_else(|| error(ErrorCode::Stale,"source version changed"))?;
            let source_id = source.id.clone();
            let source_version = source.version;
            let cursor = match fork.mode {
                CursorMode::Restart => TrainCursor {epoch:0.try_into()?,index:0.try_into()?},
                CursorMode::Continue => position(db, &source)?.ok_or_else(|| error(ErrorCode::CheckpointIncompatible,"historical Train cursor is unknown"))?,
            };
            let schema = source.spec.schema_sha256;
            let mut spec: SpecInput = from_value(to_value(&source.spec)?)?;
            spec.key = fork.key;
            spec.name = fork.name;
            if let Some(training) = fork.training {
                spec.training = training;
            }
            let spec = normalize(spec)?;
            if schema != spec.schema_sha256 {
                return Err(error(ErrorCode::CheckpointIncompatible, "branch tensor schema changed"));
            }
            register_row(db,&fork.id,&spec,at)?;
            change(db,&fork.id,Status::Created,Status::Provisioning,at)?;
            append(db,&fork.id,1,(cp.hash,cp.frozen),None,Value::Null,at)?;
            let origin=json!({"source_expert":source_id,"source_version":source_version,
                "parent_sha256":cp.hash,"cursor_mode":fork.mode,"train_cursor":cursor,"optimizer_state":"reset_per_job"});
            db.execute("INSERT INTO expert_branches_v1 VALUES (?,?)",params![fork.id,encode(&origin)?]).map_err(sql_error)?;
            record_cursor(db,&fork.id,1,cursor)?;
            change(db,&fork.id,Status::Provisioning,Status::Ready,at)?;
            find(db,&fork.id,None)
        })?.resolve().await
    }

    /// Import a verified Node expert bundle into a distinct branch.
    pub async fn import_buffer(
        &self,
        id: String,
        envelope: &[u8],
        weights: Vec<u8>,
        key: &PublicIdentity,
        at: Timestamp,
    ) -> Result<ExpertVersion> {
        validate_id(&id)?;
        let (spec, expected, frozen) = import_spec(envelope, key)?;
        let weight = buffer_artifact(&weights, &spec)?;
        verify_identity(&weight, expected, frozen)?;
        self.store
            .publish_fusion(weight.artifact, Cursor::new(weights))?
            .resolve()
            .await?;
        self.import_version(id, spec, weight, at).await
    }

    pub async fn import_file(
        &self,
        id: String,
        envelope: &[u8],
        mut file: File,
        key: &PublicIdentity,
        at: Timestamp,
    ) -> Result<ExpertVersion> {
        validate_id(&id)?;
        let (spec, expected, frozen) = import_spec(envelope, key)?;
        let weight = file_artifact(&mut file, &spec)?;
        verify_identity(&weight, expected, frozen)?;
        self.store
            .publish_fusion_weight(weight.artifact, file)?
            .resolve()
            .await?;
        self.import_version(id, spec, weight, at).await
    }

    async fn import_version(
        &self,
        id: String,
        spec: Spec,
        weight: Weight,
        at: Timestamp,
    ) -> Result<ExpertVersion> {
        self.store
            .transaction(Store::Fusion, move |db| {
                register_row(db, &id, &spec, at)?;
                change(db, &id, Status::Created, Status::Provisioning, at)?;
                remember_layout(db, &weight)?;
                append(
                    db,
                    &id,
                    1,
                    (weight.artifact.sha256, weight.frozen),
                    None,
                    Value::Null,
                    at,
                )?;
                change(db, &id, Status::Provisioning, Status::Ready, at)?;
                find(db, &id, None)
            })?
            .resolve()
            .await
    }

    pub async fn append_buffer(
        &self,
        id: String,
        bytes: Vec<u8>,
        request: Append,
    ) -> Result<ExpertVersion> {
        let spec = self.get(id.clone(), None).await?.spec;
        let weight = buffer_artifact(&bytes, &spec)?;
        self.store
            .publish_fusion(weight.artifact, Cursor::new(bytes))?
            .resolve()
            .await?;
        self.append_version(id, weight, request).await
    }

    pub async fn append_file(
        &self,
        id: String,
        mut file: File,
        request: Append,
    ) -> Result<ExpertVersion> {
        let spec = self.get(id.clone(), None).await?.spec;
        let weight = file_artifact(&mut file, &spec)?;
        self.store
            .publish_fusion_weight(weight.artifact, file)?
            .resolve()
            .await?;
        self.append_version(id, weight, request).await
    }

    async fn append_version(
        &self,
        id: String,
        weight: Weight,
        request: Append,
    ) -> Result<ExpertVersion> {
        let Append {
            expected_head,
            parent_version,
            metrics,
            at,
        } = request;
        self.store
            .transaction(Store::Fusion, move |db| {
                let current = find(db, &id, None)?;
                if current.version != expected_head
                    || !matches!(
                        current.status,
                        Status::Provisioning | Status::Training | Status::Aggregating
                    )
                {
                    return Err(error(
                        ErrorCode::Stale,
                        "expert head changed or cannot accept a checkpoint",
                    ));
                }
                let parent = if let Some(version) = parent_version {
                    let base = training_base(db, &id)?;
                    if base.version != version {
                        return Err(error(
                            ErrorCode::Conflict,
                            "expert training parent is no longer active",
                        ));
                    }
                    base.checkpoint
                } else {
                    current.checkpoint
                };
                if parent
                    .as_ref()
                    .is_some_and(|checkpoint| checkpoint.frozen != weight.frozen)
                {
                    return Err(error(
                        ErrorCode::FrozenAChanged,
                        "frozen expert tensors differ",
                    ));
                }
                remember_layout(db, &weight)?;
                append(
                    db,
                    &id,
                    current.version + 1,
                    (weight.artifact.sha256, weight.frozen),
                    parent.map(|p| p.hash),
                    metrics,
                    at,
                )?;
                find(db, &id, None)
            })?
            .resolve()
            .await
    }

    /// Candidate assessment and accepted cursor are committed by one Fusion SQL transaction.
    pub async fn assess(
        &self,
        id: String,
        version: u64,
        checkpoint: Sha256Digest,
        assessment: Assessment,
        next: TrainCursor,
        at: Timestamp,
    ) -> Result<ExpertVersion> {
        self.store
            .transaction(Store::Fusion, move |db| {
                let expert = find(db, &id, None)?;
                let current = expert
                    .checkpoint
                    .as_ref()
                    .filter(|value| value.hash == checkpoint && expert.version == version)
                    .ok_or_else(|| {
                        error(
                            ErrorCode::Stale,
                            "assessment no longer matches the candidate",
                        )
                    })?;
                let passed = assessment.passed();
                if assessment.dataset() == expert.spec.dataset_sha256 {
                    return Err(error(
                        ErrorCode::ForbiddenScope,
                        "Train manifest cannot drive Validation acceptance",
                    ));
                }
                let mut fields = serde_json::to_value(&assessment)
                    .map_err(|_| error(ErrorCode::InvalidSchema, "invalid assessment"))?;
                fields
                    .as_object_mut()
                    .expect("assessment object")
                    .remove("passed");
                if let Some(record) = &current.assessment {
                    let mut expected = fields.clone();
                    expected["passed"] = json!(passed);
                    if canonical(record, SPEC_LIMIT)? != canonical(&expected, SPEC_LIMIT)?
                        || passed && position(db, &expert)? != Some(next)
                    {
                        return Err(error(
                            ErrorCode::DuplicateDifferent,
                            "assessment or cursor differs from the durable decision",
                        ));
                    }
                    return Ok(expert);
                }
                if expert.status != Status::Evaluating {
                    return Err(error(
                        ErrorCode::InvalidTransition,
                        "expert candidate is not being evaluated",
                    ));
                }
                let source = training_base(db, &id)?;
                let before = position(db, &source)?.ok_or_else(|| {
                    error(
                        ErrorCode::CheckpointIncompatible,
                        "accepted Train cursor is unknown",
                    )
                })?;
                if (next.epoch, next.index) < (before.epoch, before.index) {
                    return Err(error(
                        ErrorCode::Stale,
                        "accepted Train cursor cannot move backward",
                    ));
                }
                db.execute(
                    "INSERT INTO expert_validation VALUES (?,?,?,?)",
                    params![id, version, encode(&fields)?, passed],
                )
                .map_err(sql_error)?;
                if passed {
                    record_cursor(db, &id, version, next)?;
                }
                change(
                    db,
                    &id,
                    Status::Evaluating,
                    if passed {
                        Status::Validated
                    } else {
                        Status::Rejected
                    },
                    at,
                )?;
                find(db, &id, None)
            })?
            .resolve()
            .await
    }
}

fn encode(value: &impl Serialize) -> Result<String> {
    String::from_utf8(canonical(value, SPEC_LIMIT)?)
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid Fusion JSON bytes"))
}

fn to_value(value: &impl Serialize) -> Result<Value> {
    serde_json::to_value(value)
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid expert definition"))
}

fn checkpoint_view(expert: &ExpertVersion) -> Result<Value> {
    let checkpoint = expert
        .checkpoint
        .as_ref()
        .ok_or_else(|| error(ErrorCode::NotFound, "expert version not found"))?;
    let mut checkpoint = to_value(checkpoint)?;
    checkpoint["version"] = json!(expert.version);
    Ok(checkpoint)
}

fn version_history(db: &Connection, id: &str, version: u64) -> Result<Value> {
    let expert = find(db, id, Some(version))?;
    let mut record = checkpoint_view(&expert)?;
    record["train_cursor"] = to_value(&position(db, &expert)?)?;
    let mut measurements = db
        .prepare(
            "SELECT measurement,created FROM expert_measurements_v1
        WHERE expert=? AND version=? ORDER BY created DESC LIMIT 16",
        )
        .map_err(sql_error)?;
    let measurements = measurements
        .query_map(params![id, version], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
        })
        .map_err(sql_error)?;
    let mut values = Vec::new();
    for row in measurements {
        let (payload, time) = row.map_err(sql_error)?;
        let mut measurement: Value = decode(&payload)?;
        let map = measurement.as_object_mut().ok_or_else(|| {
            error(
                ErrorCode::InvalidSchema,
                "invalid historical evaluation measurement",
            )
        })?;
        map.insert("created_at".to_owned(), json!(time));
        values.push(measurement);
    }
    record["measurements"] = json!(values);
    let mut measurements = db
        .prepare(
            "SELECT id,evidence,created FROM fusion_expert_test_measurements_v1
        WHERE expert=? AND version=? ORDER BY created DESC LIMIT 16",
        )
        .map_err(sql_error)?;
    let measurements = measurements
        .query_map(params![id, version], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, u64>(2)?,
            ))
        })
        .map_err(sql_error)?;
    let mut values = Vec::new();
    for row in measurements {
        let (test_id, payload, time) = row.map_err(sql_error)?;
        let evidence: Value = decode(&payload)?;
        let mut measurement = evidence["receipt"]["manifest"]["measurement"].clone();
        let map = measurement.as_object_mut().ok_or_else(|| {
            error(
                ErrorCode::InvalidSchema,
                "invalid historical Test measurement",
            )
        })?;
        map.insert("id".to_owned(), json!(test_id));
        map.insert("created_at".to_owned(), json!(time));
        values.push(measurement);
    }
    record["test_measurements"] = json!(values);
    Ok(record)
}

fn from_value<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value)
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid expert definition"))
}

fn import_spec(
    envelope: &[u8],
    key: &PublicIdentity,
) -> Result<(Spec, Sha256Digest, Sha256Digest)> {
    let signed = verify_envelope(envelope, key)?;
    if signed.kind() != &EnvelopeKind::Manifest {
        return Err(error(
            ErrorCode::InvalidSchema,
            "expected signed expert manifest",
        ));
    }
    let parsed: Value = serde_json::from_slice(signed.canonical_payload())
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid expert manifest"))?;
    if parsed["kind"] != "expert" {
        return Err(error(
            ErrorCode::ForbiddenScope,
            "manifest is outside expert import scope",
        ));
    }
    let expert = &parsed["expert"];
    let spec = normalize(from_value(expert.clone())?)?;
    if parse_digest(&expert["schema_sha256"])? != spec.schema_sha256 {
        return Err(error(
            ErrorCode::HashMismatch,
            "signed expert tensor schema differs",
        ));
    }
    let checkpoint = &expert["checkpoint"];
    Ok((
        spec,
        parse_digest(&checkpoint["hash"])?,
        parse_digest(&checkpoint["frozen"])?,
    ))
}

fn verify_identity(weight: &Weight, expected: Sha256Digest, frozen: Sha256Digest) -> Result<()> {
    if weight.artifact.sha256 != expected || weight.frozen != frozen {
        return Err(error(
            ErrorCode::HashMismatch,
            "signed checkpoint identity differs",
        ));
    }
    Ok(())
}

fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value)
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid stored Fusion record"))
}

fn parse_digest(value: &Value) -> Result<Sha256Digest> {
    value
        .as_str()
        .ok_or_else(|| error(ErrorCode::InvalidSchema, "checkpoint hash is required"))?
        .parse()
}

fn validate_id(id: &str) -> Result<()> {
    if id.len() == 36
        && id.bytes().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == b'-'
            } else {
                c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
            }
        })
    {
        Ok(())
    } else {
        Err(error(ErrorCode::InvalidSchema, "invalid expert identifier"))
    }
}

fn buffer_artifact(bytes: &[u8], spec: &Spec) -> Result<Weight> {
    if spec.storage != WeightStorage::Buffer || bytes.len() as u64 > BUFFER_LIMIT {
        return Err(error(
            ErrorCode::TooLarge,
            "buffer checkpoint exceeds its declared storage profile",
        ));
    }
    let verified = verify_file(
        &mut Cursor::new(bytes),
        bytes.len() as u64,
        Layout::Legacy,
        Some(&spec.tensors),
    )?;
    Ok(Weight {
        artifact: Artifact {
            sha256: verified.sha256,
            bytes: bytes.len() as u64,
        },
        frozen: verified.frozen,
        layout: None,
    })
}

fn file_artifact(file: &mut File, spec: &Spec) -> Result<Weight> {
    if spec.storage != WeightStorage::File {
        return Err(error(
            ErrorCode::Conflict,
            "expert does not have a streamed storage profile",
        ));
    }
    let layout = StreamLayout::index(file, FILE_LIMIT + BUFFER_LIMIT)?;
    let checked = verify_file(file, layout.bytes, Layout::Fusion, Some(&spec.tensors))?;
    if checked.sha256 != layout.sha256 {
        return Err(error(
            ErrorCode::HashMismatch,
            "checkpoint changed during indexing",
        ));
    }
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))
        .map_err(|_| error(ErrorCode::Unavailable, "checkpoint could not be rewound"))?;
    Ok(Weight {
        artifact: Artifact {
            sha256: layout.sha256,
            bytes: layout.bytes,
        },
        frozen: checked.frozen,
        layout: Some(layout),
    })
}

fn weight_layout(db: &Connection, hash: Sha256Digest) -> Result<Option<StreamLayout>> {
    db.query_row(
        "SELECT layout FROM weight_files WHERE hash=?",
        [hash.to_string()],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .map_err(sql_error)?
    .map(|saved| decode(&saved))
    .transpose()
}

fn remember_layout(db: &Connection, weight: &Weight) -> Result<()> {
    if let Some(layout) = &weight.layout {
        if let Some(existing) = weight_layout(db, layout.sha256)? {
            if existing.sha256 != layout.sha256 || existing.bytes != layout.bytes {
                return Err(error(
                    ErrorCode::HashMismatch,
                    "stored file layout has a different identity",
                ));
            }
        } else {
            db.execute(
                "INSERT INTO weight_files VALUES (?,?,?)",
                params![layout.sha256.to_string(), layout.bytes, encode(layout)?],
            )
            .map_err(sql_error)?;
        }
    }
    Ok(())
}

fn register_row(db: &Connection, id: &str, spec: &Spec, at: Timestamp) -> Result<()> {
    db.execute(
        "INSERT INTO experts VALUES (?,?,?,0)",
        params![id, encode(spec)?, Status::Created.wire()],
    )
    .map_err(sql_error)?;
    db.execute(
        "INSERT INTO expert_events(expert,status,created) VALUES (?,?,?)",
        params![id, Status::Created.wire(), at.get()],
    )
    .map_err(sql_error)?;
    Ok(())
}

pub(crate) fn change(
    db: &Connection,
    id: &str,
    from: Status,
    to: Status,
    at: Timestamp,
) -> Result<()> {
    if !from.next().contains(&to)
        || db
            .execute(
                "UPDATE experts SET status=? WHERE id=? AND status=?",
                params![to.wire(), id, from.wire()],
            )
            .map_err(sql_error)?
            != 1
    {
        return Err(error(
            ErrorCode::Conflict,
            "expert status does not permit the transition",
        ));
    }
    db.execute(
        "INSERT INTO expert_events(expert,status,created) VALUES (?,?,?)",
        params![id, to.wire(), at.get()],
    )
    .map_err(sql_error)?;
    Ok(())
}

fn append(
    db: &Connection,
    id: &str,
    version: u64,
    (hash, frozen): (Sha256Digest, Sha256Digest),
    parent: Option<Sha256Digest>,
    metrics: Value,
    at: Timestamp,
) -> Result<()> {
    let metrics = (!metrics.is_null()).then(|| encode(&metrics)).transpose()?;
    db.execute(
        "INSERT INTO checkpoints VALUES (?,?,?,?,?,?,?)",
        params![
            id,
            version,
            hash.to_string(),
            frozen.to_string(),
            parent.map(|h| h.to_string()),
            metrics,
            at.get()
        ],
    )
    .map_err(sql_error)?;
    db.execute(
        "UPDATE experts SET version=? WHERE id=?",
        params![version, id],
    )
    .map_err(sql_error)?;
    Ok(())
}

pub(crate) fn find(db: &Connection, id: &str, version: Option<u64>) -> Result<ExpertVersion> {
    let (spec, status, current): (String, String, u64) = db
        .query_row(
            "SELECT spec,status,version FROM experts WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| error(ErrorCode::NotFound, "expert not found"))?;
    let requested = version.unwrap_or(current);
    let checkpoint=db.query_row("SELECT h.hash,h.parent,h.frozen,h.metrics,h.created,v.metrics,v.passed FROM checkpoints h LEFT JOIN expert_validation v USING(expert,version) WHERE h.expert=? AND h.version=?",
        params![id,requested],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,String>(2)?,r.get::<_,Option<String>>(3)?,r.get::<_,u64>(4)?,r.get::<_,Option<String>>(5)?,r.get::<_,Option<bool>>(6)?)))
        .optional().map_err(sql_error)?;
    if version.is_some() && checkpoint.is_none() {
        return Err(error(ErrorCode::NotFound, "expert version not found"));
    }
    let checkpoint = checkpoint
        .map(
            |(hash, parent, frozen, metrics, created, assessed, passed)| {
                let assessment = assessed
                    .map(|v| {
                        let mut obj: Value = decode(&v)?;
                        obj["passed"] = json!(passed.unwrap_or(false));
                        Ok::<_, kvalah_core::KvalahError>(obj)
                    })
                    .transpose()?;
                Ok::<_, kvalah_core::KvalahError>(Checkpoint {
                    hash: hash.parse()?,
                    parent: parent.map(|v| v.parse()).transpose()?,
                    frozen: frozen.parse()?,
                    metrics: decode(metrics.as_deref().unwrap_or("null"))?,
                    created_at: Timestamp::try_from(created)?,
                    assessment,
                })
            },
        )
        .transpose()?;
    let branch = db
        .query_row(
            "SELECT origin FROM expert_branches_v1 WHERE expert=?",
            [id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_error)?;
    Ok(ExpertVersion {
        spec: decode(&spec)?,
        id: id.into(),
        status: serde_json::from_value(json!(status))
            .map_err(|_| error(ErrorCode::InvalidSchema, "invalid expert state"))?,
        version: if checkpoint.is_some() { requested } else { 0 },
        checkpoint,
        branch: branch.map(|v| decode(&v)).transpose()?,
    })
}

fn training_base(db: &Connection, id: &str) -> Result<ExpertVersion> {
    let version=db.query_row("SELECT c.version FROM checkpoints c LEFT JOIN expert_validation v USING(expert,version) WHERE c.expert=? AND (c.parent IS NULL OR v.passed=1) ORDER BY coalesce(v.passed,0) DESC,c.version DESC LIMIT 1",
        [id],|r|r.get(0)).optional().map_err(sql_error)?;
    find(db, id, version)
}

fn position(db: &Connection, version: &ExpertVersion) -> Result<Option<TrainCursor>> {
    let exact = db
        .query_row(
            "SELECT epoch,cursor FROM fusion_accepted_progress_v1 WHERE expert=? AND version=?",
            params![version.id, version.version],
            |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    if let Some((epoch, index)) = exact {
        return Ok(Some(TrainCursor {
            epoch: epoch.try_into()?,
            index: index.try_into()?,
        }));
    }
    if let Some(branch) = &version.branch
        && version.version == 1
    {
        return serde_json::from_value(branch["train_cursor"].clone())
            .map(Some)
            .map_err(|_| error(ErrorCode::InvalidSchema, "stored branch cursor is invalid"));
    }
    if version
        .checkpoint
        .as_ref()
        .is_none_or(|p| p.parent.is_none())
    {
        return Ok(Some(TrainCursor {
            epoch: 0.try_into()?,
            index: 0.try_into()?,
        }));
    }
    if let Some(checkpoint) = &version.checkpoint
        && checkpoint
            .assessment
            .as_ref()
            .is_some_and(|assessment| assessment["passed"] == true)
        && db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='leases')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .map_err(sql_error)?
    {
        let saved=db.query_row(
            "SELECT r.config FROM runs r JOIN leases l ON l.run=r.id WHERE r.expert=? AND r.status='VALIDATED'
             AND r.checkpoint=? AND l.state='committed' AND json_extract(l.result,'$.version')=? ORDER BY r.rowid DESC LIMIT 1",
             params![version.id,checkpoint.hash.to_string(),version.version],|r|r.get::<_,String>(0)).optional().map_err(sql_error)?;
        if let Some(saved) = saved {
            let config: Value = decode(&saved)?;
            return from_value(config["committedPosition"].clone());
        }
    }
    Ok(None)
}

fn record_cursor(db: &Connection, id: &str, version: u64, cursor: TrainCursor) -> Result<()> {
    db.execute(
        "INSERT INTO fusion_accepted_progress_v1 VALUES (?,?,?,?)",
        params![id, version, cursor.epoch.get(), cursor.index.get()],
    )
    .map_err(sql_error)?;
    Ok(())
}
