use super::{Field, Fields, required_nullable};
use kvalah_core::{
    ArtifactHash, AssignmentId, ByteCount, CheckpointHash, DeviceId, ErrorCode, ExperimentId,
    ExpertId, ProtocolVersion, RoundId, RuntimeFingerprint, SafeIndex, SessionId, Sha256Digest,
    Timestamp, TokenCount, TrainCursor,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Health {
    pub ok: bool,
    pub server_time: Timestamp,
    pub protocol_version: ProtocolVersion,
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub error: ErrorReply,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorReply {
    pub code: ErrorCode,
    pub message: String,
    pub correlation_id: String,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub details: Field<Fields>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Registration {
    Pending,
    Active,
    Revoked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSession {
    pub session_id: SessionId,
    pub state: Registration,
    pub server_time: Timestamp,
    pub heartbeat_s: SafeIndex,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub enum Backend {
    #[serde(rename = "cuda")]
    Cuda,
    #[serde(rename = "mlx")]
    Mlx,
    #[serde(rename = "torch-cpu-test")]
    TorchCpuTest,
    #[serde(rename = "mock")]
    Mock,
    #[serde(rename = "native-cpu")]
    NativeCpu,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct RuntimeIdentity {
    pub os: String,
    pub python: String,
    pub sidecar: String,
    pub kvalah: String,
    #[serde(default)]
    pub os_version: Option<String>,
    #[serde(default)]
    pub mlx: Option<String>,
    #[serde(default)]
    pub torch: Option<String>,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct RuntimeEvidence {
    pub protocol: u16,
    pub backend: Backend,
    pub fingerprint: RuntimeFingerprint,
    pub runtime: RuntimeIdentity,
}

impl RuntimeEvidence {
    pub fn into_dev8_runtime(mut self) -> Option<Self> {
        fn short(text: &str) -> bool {
            let length = text.encode_utf16().count();
            (1..=100).contains(&length) && !text.chars().any(|c| c <= '\x1f')
        }
        self.runtime.os_version = self.runtime.os_version.take().filter(|s| short(s));
        self.runtime.mlx = self.runtime.mlx.take().filter(|s| short(s));
        self.runtime.torch = self.runtime.torch.take().filter(|s| short(s));
        let rt = &self.runtime;
        let valid = self.protocol == 1
            && rt.sidecar == "0.4.0"
            && [&rt.os, &rt.python, &rt.kvalah]
                .into_iter()
                .all(|value| short(value))
            && match self.backend {
                Backend::Cuda => rt.torch.as_deref().is_some_and(short),
                Backend::Mlx => rt.mlx.as_deref().is_some_and(short),
                _ => true,
            };
        valid.then_some(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeCheck {
    pub checked_at: Timestamp,
    pub app_version: String,
    pub evidence: RuntimeEvidence,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceVariant {
    pub profile_id: String,
    pub variant_id: String,
    pub files_digest: ArtifactHash,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceCapabilities {
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub backend: Field<Backend>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub runtime: Field<RuntimeIdentity>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub runtime_check: Field<RuntimeCheck>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub app_build: Field<String>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub variants: Field<Vec<DeviceVariant>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fusion_evaluation_v1: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fusion_reliable_v1: Option<bool>,
    #[serde(flatten)]
    pub other: Fields,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GovernorStatus {
    pub state: String,
    pub eligible: bool,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub pause_reason: Field<String>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub blocking_reason: Field<String>,
    #[serde(flatten)]
    pub other: Fields,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Heartbeat {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub status: Field<GovernorStatus>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub metrics: Field<Fields>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub capabilities: Field<DeviceCapabilities>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub runtime_version: Field<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputeAssignment {
    pub protocol_version: ProtocolVersion,
    pub task_type: String,
    pub task_id: AssignmentId,
    pub lease_id: String,
    pub experiment_id: ExperimentId,
    pub round: SafeIndex,
    pub round_attempt: SafeIndex,
    pub device_id: DeviceId,
    pub base_adapter_hash: CheckpointHash,
    #[serde(rename = "frozen_A_hash")]
    pub frozen_a_hash: Sha256Digest,
    pub schema_hash: Sha256Digest,
    pub dataset_shard_hash: ArtifactHash,
    pub expected_supervised_tokens: TokenCount,
    pub lease_expires_at: Timestamp,
    pub round_deadline_at: Timestamp,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub model_files_digest: Field<ArtifactHash>,
    #[serde(flatten)]
    pub parameters: Fields,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactPart {
    pub sha256: ArtifactHash,
    pub bytes: ByteCount,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamedArtifact {
    pub sha256: ArtifactHash,
    pub bytes: ByteCount,
    pub chunk_bytes: ByteCount,
    pub parts: Vec<ArtifactPart>,
    #[serde(flatten)]
    pub other: Fields,
}

impl StreamedArtifact {
    pub fn valid_layout(&self) -> bool {
        let bytes = self.bytes.get();
        let chunk = self.chunk_bytes.get();
        bytes > 0
            && bytes <= 32 * (1 << 30)
            && [1 << 18, 1 << 19, 1 << 20, 2 << 20, 4 << 20].contains(&chunk)
            && self.parts.len() <= 8192
            && self.parts.len() as u64 == bytes.div_ceil(chunk)
            && self
                .parts
                .iter()
                .enumerate()
                .all(|(index, part)| part.bytes.get() == (bytes - index as u64 * chunk).min(chunk))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetShard {
    pub sha256: ArtifactHash,
    pub rows: SafeIndex,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetTokenCounts {
    pub processed: TokenCount,
    pub supervised: TokenCount,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Splits<T> {
    pub train: T,
    pub validation: T,
    pub test: T,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetManifest {
    pub dataset_id: String,
    pub revision: String,
    pub license: String,
    pub provenance: String,
    pub max_length: SafeIndex,
    pub tokenizer_hash: Sha256Digest,
    pub chat_template_hash: Sha256Digest,
    pub split_seed: SafeIndex,
    pub split_counts: Splits<SafeIndex>,
    pub tokens_by_split: Splits<DatasetTokenCounts>,
    pub shards: Splits<Vec<DatasetShard>>,
    pub split_fingerprint: Sha256Digest,
    #[serde(flatten)]
    pub other: Fields,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrainingContract {
    pub id: RoundId,
    pub allowed_workers: Vec<DeviceId>,
    pub parent: CheckpointHash,
    pub parent_version: SafeIndex,
    pub dataset_sha256: ArtifactHash,
    pub context: SafeIndex,
    pub cursor: TrainCursor,
    pub next_cursor: TrainCursor,
    pub quorum: SafeIndex,
    pub train_tokens: TokenCount,
    pub aggregation: String,
    pub missing_result: MissingResult,
    pub acceptance: TrainingAcceptance,
    pub slots: Vec<TrainingSlot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissingResult {
    pub policy: String,
    pub timeout_ms: SafeIndex,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrainingAcceptance {
    pub require_all_slots: bool,
    pub exact_tokens: bool,
    pub frozen_tensors: String,
    pub metric: String,
    pub min_relative_improvement: f64,
    #[serde(deserialize_with = "required_nullable")]
    pub max_relative_perplexity_growth: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrainingSlot {
    pub slot: SafeIndex,
    pub device_id: DeviceId,
    #[serde(deserialize_with = "required_nullable")]
    pub backend: Option<Backend>,
    #[serde(deserialize_with = "required_nullable")]
    pub model_variant: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub model_sha256: Option<ArtifactHash>,
    #[serde(deserialize_with = "required_nullable")]
    pub runtime: Option<RuntimeEvidence>,
    pub train_indices: Vec<SafeIndex>,
    pub train_sha256: ArtifactHash,
    pub tokens: TokenCount,
    pub steps: SafeIndex,
    #[serde(deserialize_with = "required_nullable")]
    pub parameter_mask: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FusionAssignment {
    pub id: AssignmentId,
    pub device: DeviceId,
    pub parent: CheckpointHash,
    pub artifacts: Vec<StreamedArtifact>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub runtime_evidence: Field<RuntimeEvidence>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub round_contract_sha256: Field<Sha256Digest>,
    #[serde(flatten)]
    pub other: Fields,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepTelemetry {
    pub step: SafeIndex,
    pub loss: f64,
    pub supervised_tokens: TokenCount,
    #[serde(flatten)]
    pub measurements: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GovernorEventKind {
    Paused,
    Resumed,
    Throttled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GovernorEvent {
    pub kind: GovernorEventKind,
    pub reason: String,
    pub at_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrainingReceipt {
    pub format: String,
    pub assignment_id: AssignmentId,
    pub device_id: DeviceId,
    pub parent_sha256: CheckpointHash,
    pub train_sha256: ArtifactHash,
    #[serde(deserialize_with = "required_nullable")]
    pub round_contract_sha256: Option<Sha256Digest>,
    pub update_sha256: ArtifactHash,
    pub supervised_tokens: TokenCount,
    pub steps: SafeIndex,
    pub status: String,
    pub frozen_unchanged: bool,
    pub metrics: BTreeMap<String, f64>,
    pub governor_events: Vec<GovernorEvent>,
    pub runtime: RuntimeEvidence,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationMode {
    Bare,
    Candidate,
    Paired,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationOperation {
    Evaluate,
    Preflight,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationSplit {
    Validation,
    Test,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationContract {
    pub protocol_version: u16,
    pub kind: String,
    pub operation: EvaluationOperation,
    pub assignment_id: AssignmentId,
    pub evaluation_id: String,
    pub device_id: DeviceId,
    pub backend: Backend,
    pub model_sha256: ArtifactHash,
    pub evaluation_mode: EvaluationMode,
    pub dataset_manifest_sha256: ArtifactHash,
    #[serde(deserialize_with = "required_nullable")]
    pub checkpoint_sha256: Option<CheckpointHash>,
    #[serde(deserialize_with = "required_nullable")]
    pub adapter_schema: Option<Fields>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub validation_sha256: Field<ArtifactHash>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub rows_sha256: Field<ArtifactHash>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub split: Field<EvaluationSplit>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub runtime_evidence: Field<RuntimeEvidence>,
    pub context: SafeIndex,
    pub expected_rows: SafeIndex,
    pub expected_supervised_tokens: TokenCount,
    pub memory_profile: Fields,
    pub memory_requirements: Fields,
    pub artifacts: Vec<StreamedArtifact>,
    pub lease_expires_at: Timestamp,
    pub expiration: Timestamp,
    #[serde(flatten)]
    pub other: Fields,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationPass {
    pub mode: EvaluationMode,
    pub rows: SafeIndex,
    pub supervised_tokens: TokenCount,
    #[serde(flatten)]
    pub measurements: Fields,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationReceipt {
    pub assignment_id: AssignmentId,
    pub evaluation_id: String,
    pub device_id: DeviceId,
    pub status: String,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub passes: Field<Vec<EvaluationPass>>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub calibration: Field<SignedCalibration>,
    #[serde(flatten)]
    pub other: Fields,
}

pub type SignedCalibration = super::SignedReceipt<MemoryCalibration>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryCalibration {
    pub version: u16,
    pub method: String,
    pub profile: Fields,
    pub recorded_at: Timestamp,
    pub expires_at: Timestamp,
    pub samples: Vec<MemorySample>,
    #[serde(flatten)]
    pub other: Fields,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Residency {
    Cold,
    Warm,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySample {
    pub residency: Residency,
    pub system_available_start_bytes: ByteCount,
    pub system_available_min_bytes: ByteCount,
    #[serde(flatten)]
    pub measurement: Fields,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RenewDiagnostics {
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub assignment_id: Field<AssignmentId>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub correlation_id: Field<String>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub status: Field<u16>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub code: Field<String>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub source: Field<String>,
    #[serde(default, skip_serializing_if = "Field::is_absent")]
    pub errno: Field<String>,
    #[serde(flatten)]
    pub observation: Fields,
}

impl RenewDiagnostics {
    pub fn category(&self) -> &'static str {
        let code = |name: &str| matches!(&self.code, Field::Value(value) if value == name);
        let source = |name: &str| matches!(&self.source, Field::Value(value) if value == name);
        if code("BAD_SIGNATURE") {
            return "INVALID_SIGNATURE";
        }
        if code("LEASE_EXPIRED") {
            return "EXPIRED_LEASE";
        }
        if source("http") && self.status == Field::Value(429) && code("RATE_LIMITED") {
            return "RATE_LIMITED";
        }
        if source("http") && self.status == Field::Value(503) && code("UNAVAILABLE") {
            return "UNAVAILABLE";
        }
        if matches!(&self.errno, Field::Value(value) if matches!(value.as_str(), "ETIMEDOUT" | "ESOCKETTIMEDOUT" | "TIMEOUT"))
        {
            return "TIMEOUT";
        }
        if source("transport") {
            return "TRANSPORT_ERROR";
        }
        "UNKNOWN"
    }
}

// Kept separate from an expert's numeric version or the UUID of a controlled round.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpertVersion {
    pub expert_id: ExpertId,
    pub version: SafeIndex,
}
