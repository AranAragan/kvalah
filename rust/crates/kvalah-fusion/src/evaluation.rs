use crate::{canonical, error, round::QualityRule};
use kvalah_core::{ErrorCode, MAX_SAFE_INTEGER, Result, Sha256Digest, Timestamp};
use kvalah_protocol::hash::sha256;
use kvalah_security::{EnvelopeKind, EvaluationScope, PublicIdentity, verify_envelope};
use kvalah_storage::StreamLayout;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub mod admission;

const LIMIT: usize = 4 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;
const DAY: u64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Split {
    Validation,
    Test,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Bare,
    Candidate,
    Paired,
}

impl Mode {
    fn parse(value: &Value) -> Option<Self> {
        match value.as_str()? {
            "bare" => Some(Self::Bare),
            "candidate" => Some(Self::Candidate),
            "paired" => Some(Self::Paired),
            _ => None,
        }
    }

    fn passes(self) -> &'static [&'static str] {
        match self {
            Self::Bare => &["bare"],
            Self::Candidate => &["candidate"],
            Self::Paired => &["candidate", "bare"],
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Pass {
    pub mode: String,
    pub rows: u64,
    pub supervised_tokens: u64,
    pub sum_nll: f64,
    pub nll: f64,
    pub perplexity: f64,
    pub correct_tokens: Option<u64>,
    pub token_accuracy: Option<f64>,
    pub elapsed_ms: f64,
    pub compute_ms: f64,
    pub finite_loss: bool,
    pub finite_logits: Option<bool>,
}

pub struct Assignment {
    manifest: Value,
    split: Split,
    mode: Mode,
    rows: u64,
    tokens: u64,
}

fn digest(value: &Value) -> Option<Sha256Digest> {
    value.as_str()?.parse().ok()
}
fn integer(value: &Value, min: u64) -> Option<u64> {
    value
        .as_u64()
        .filter(|n| (min..=MAX_SAFE_INTEGER).contains(n))
}
fn real(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite() && *n >= 0.0)
}

fn normal_runtime(value: &Value) -> Option<Value> {
    let mut identity = serde_json::Map::new();
    for key in [
        "os",
        "os_version",
        "python",
        "mlx",
        "torch",
        "sidecar",
        "kvalah",
    ] {
        let field = value[key].as_str().filter(|s| {
            !s.is_empty() && s.encode_utf16().count() <= 100 && !s.chars().any(|c| c < ' ')
        });
        identity.insert(key.to_owned(), json!(field));
    }
    ["os", "python", "sidecar", "kvalah"]
        .iter()
        .all(|k| !identity[*k].is_null())
        .then_some(Value::Object(identity))
}

pub(crate) fn runtime_evidence(value: &Value) -> Option<Value> {
    let runtime = normal_runtime(&value["runtime"])?;
    let backend = value["backend"].as_str()?;
    let fingerprint = digest(&value["fingerprint"])?;
    if value["protocol"] != 1
        || runtime["sidecar"] != "0.4.0"
        || !matches!(backend, "cuda" | "mlx" | "torch-cpu-test" | "mock")
        || backend == "cuda" && runtime["torch"].is_null()
        || backend == "mlx" && runtime["mlx"].is_null()
    {
        return None;
    }
    Some(json!({"protocol":1,"backend":backend,"fingerprint":fingerprint,"runtime":runtime}))
}

pub fn memory_profile(manifest: &Value, observed: &Value) -> Result<Value> {
    let runtime = normal_runtime(observed).ok_or_else(|| {
        error(
            ErrorCode::PreflightFailed,
            "evaluation runtime identity unavailable",
        )
    })?;
    let backend = manifest["backend"].as_str().unwrap_or("");
    let eligible = match backend {
        "mlx" => runtime["os"] == "darwin" && !runtime["mlx"].is_null(),
        "cuda" => !runtime["torch"].is_null(),
        _ => false,
    };
    if !eligible {
        return Err(error(
            ErrorCode::PreflightFailed,
            "evaluation requires a recognized native runtime",
        ));
    }
    let mut profile = json!({"purpose":"fusion-evaluation","version":1,"device_id":manifest["device_id"],
        "model_sha256":manifest["model_sha256"],"source_revision":manifest["source_revision"],"backend":backend,
        "quantization":manifest["quantization"],"runtime":runtime,"context":manifest["context"],
        "adapter_schema":manifest["adapter_schema"]["sha256"],
        "evaluation":{"mode":manifest["evaluation_mode"],"batch_size":1,"loss":"masked-token-nll-fp32"},"residency":["cold","warm"]});
    if !manifest["runtime_evidence"].is_null() {
        profile["runtime_fingerprint"] = manifest["runtime_evidence"]["fingerprint"].clone();
    }
    if let Some(binding) = manifest.get("evaluation_hardware") {
        if backend != "cuda" || !valid_cuda_hardware(binding) {
            return Err(error(
                ErrorCode::InvalidSchema,
                "invalid signed evaluation hardware",
            ));
        }
        profile["hardware"] = binding.clone();
    }
    Ok(profile)
}

pub fn cuda_hardware(uuid: &str) -> Option<Value> {
    let normalized = uuid
        .strip_prefix("GPU-")
        .unwrap_or(uuid)
        .to_ascii_lowercase();
    uuid_shape(&normalized)
        .then(|| json!({"version":1,"cuda_uuid_sha256":sha256(normalized.as_bytes())}))
}

pub fn valid_cuda_hardware(binding: &Value) -> bool {
    binding.as_object().is_some_and(|o| o.len() == 2)
        && binding["version"] == 1
        && digest(&binding["cuda_uuid_sha256"]).is_some()
}

fn uuid(value: &Value) -> bool {
    value.as_str().is_some_and(uuid_shape)
}

fn uuid_shape(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == b'-'
            } else {
                c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
            }
        })
}

pub fn verify_assignment(
    envelope: &[u8],
    key: &PublicIdentity,
    scope: &EvaluationScope<'_>,
    now: Timestamp,
    runtime: &Value,
) -> Result<Assignment> {
    let signed = verify_envelope(envelope, key)?;
    signed.authorize_evaluation(scope, now)?;
    let manifest = serde_json::from_slice(signed.canonical_payload()).map_err(|_| {
        error(
            ErrorCode::InvalidSchema,
            "invalid signed evaluation manifest",
        )
    })?;
    Assignment::validate(manifest, runtime, true)
}

impl Assignment {
    /// Validate Coordinator-owned input before attaching the admission decision
    /// and signing. Worker-supplied assignments use `verify_assignment`.
    pub fn prepare(manifest: Value, observed: &Value) -> Result<Self> {
        Self::validate(manifest, observed, false)
    }

    fn validate(manifest: Value, observed: &Value, issued: bool) -> Result<Self> {
        let f = &manifest;
        let invalid = || error(ErrorCode::InvalidSchema, "invalid evaluation contract");
        if !matches!(f["operation"].as_str(), Some("evaluate" | "preflight")) {
            return Err(invalid());
        }
        let split = match f["split"].as_str() {
            None | Some("validation") => Split::Validation,
            Some("test") => Split::Test,
            _ => return Err(invalid()),
        };
        let mode = Mode::parse(&f["evaluation_mode"]).ok_or_else(invalid)?;
        let rows = integer(&f["expected_rows"], 1)
            .filter(|n| *n <= 4096)
            .ok_or_else(invalid)?;
        let context = integer(&f["context"], 2)
            .filter(|n| *n <= 8192)
            .ok_or_else(invalid)?;
        let tokens = integer(&f["expected_supervised_tokens"], 1)
            .filter(|n| *n <= rows * (context - 1))
            .ok_or_else(invalid)?;
        let has_runtime = !f["runtime_evidence"].is_null();
        let model = digest(&f["model_sha256"])
            .ok_or_else(|| error(ErrorCode::ModelUnverified, "missing signed model identity"))?;
        let revision = f["source_revision"].as_str().unwrap_or("");
        let variant = if f["backend"] == "mlx" {
            "mlx-affine-4bit-g64"
        } else {
            "cuda-nf4"
        };
        let provenance = &f["model_provenance"];
        if f["quantization"] != variant
            || revision.len() != 40
            || !revision
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || digest(&provenance["model_sha256"]) != Some(model)
            || provenance["source_revision"] != revision
            || provenance["official_source_verified"] != true
            || f["backend"] == "mlx"
                && (provenance["conversion"] != "local_attestation"
                    || digest(&provenance["attestation_sha256"]).is_none())
        {
            return Err(error(
                ErrorCode::ModelUnverified,
                "evaluation model provenance differs",
            ));
        }
        if !uuid(&f["assignment_id"])
            || !uuid(&f["evaluation_id"])
            || split == Split::Test && (!has_runtime || !f["validation_sha256"].is_null())
            || has_runtime && runtime_evidence(&f["runtime_evidence"]).is_none()
            || f["memory_profile"] != memory_profile(f, observed)?
        {
            return Err(invalid());
        }
        let schema = &f["adapter_schema"];
        let checkpoint = digest(&f["checkpoint_sha256"]);
        let correct_adapter = if mode == Mode::Bare {
            f["checkpoint_sha256"].is_null() && schema.is_null()
        } else {
            checkpoint.is_some()
                && schema["tensors"].as_array().is_some_and(|v| !v.is_empty())
                && !schema["spec"].is_null()
                && digest(&schema["sha256"]) == Some(sha256(&canonical(&schema["tensors"], LIMIT)?))
        };
        if !correct_adapter {
            return Err(error(
                ErrorCode::InvalidTensor,
                "invalid signed evaluation adapter schema",
            ));
        }
        let split_hash = digest(
            f.get("rows_sha256")
                .filter(|v| !v.is_null())
                .unwrap_or(&f["validation_sha256"]),
        )
        .ok_or_else(invalid)?;
        let manifest_hash = digest(&f["dataset_manifest_sha256"]).ok_or_else(invalid)?;
        let artifacts = f["artifacts"].as_array().ok_or_else(invalid)?;
        let expected = if f["operation"] == "preflight" {
            0
        } else {
            2 + usize::from(checkpoint.is_some())
        };
        if artifacts.len() != expected {
            return Err(error(
                ErrorCode::HashMismatch,
                "evaluation references differ from the signed split",
            ));
        }
        let mut kinds = BTreeSet::new();
        for part in artifacts {
            let kind = part["kind"].as_str().ok_or_else(invalid)?;
            let target = match kind {
                "validation" if split == Split::Validation => Some(split_hash),
                "test" if split == Split::Test => Some(split_hash),
                "manifest" => Some(manifest_hash),
                "checkpoint" => checkpoint,
                _ => None,
            };
            if target.is_none() || target != digest(&part["sha256"]) || !kinds.insert(kind) {
                return Err(error(
                    ErrorCode::HashMismatch,
                    "evaluation reference has the wrong identity",
                ));
            }
            let layout: StreamLayout =
                serde_json::from_value(json!({"sha256":part["sha256"],"bytes":part["bytes"],
                "chunk_bytes":part["chunk_bytes"],"parts":part["parts"]}))
                .map_err(|_| invalid())?;
            layout.validate()?;
        }
        let memory = &f["memory_requirements"];
        if issued
            && (integer(&memory["ram_bytes"], 1).is_none()
                || integer(&memory["vram_bytes"], 0).is_none()
                || f["backend"] == "mlx"
                    && (memory["unified_memory"]["version"] != 1
                        || integer(&memory["unified_memory"]["cold"]["working_set_bytes"], 1)
                            .is_none()))
        {
            return Err(invalid());
        }
        Ok(Self {
            manifest,
            split,
            mode,
            rows,
            tokens,
        })
    }

    pub fn manifest(&self) -> &Value {
        &self.manifest
    }

    pub fn split(&self) -> Split {
        self.split
    }

    pub fn verify_preflight(
        &self,
        envelope: &[u8],
        worker: &PublicIdentity,
        now: Timestamp,
    ) -> Result<Calibration> {
        let f = self.manifest();
        let device = f["device_id"]
            .as_str()
            .ok_or_else(|| error(ErrorCode::InvalidSchema, "missing evaluation device"))?;
        let verified = verify_calibration(envelope, worker, device, now)?;
        let r = verified.record();
        if f["operation"] != "preflight"
            || r["assignment_id"] != f["assignment_id"]
            || r["evaluation_id"] != f["evaluation_id"]
            || canonical(&r["profile"], LIMIT)? != canonical(&f["memory_profile"], LIMIT)?
            || !f["runtime_evidence"].is_null()
                && (r["split"] != json!(self.split)
                    || r["rows_sha256"]
                        != f.get("rows_sha256")
                            .filter(|row| !row.is_null())
                            .unwrap_or(&f["validation_sha256"])
                            .clone()
                    || runtime_evidence(&r["runtime_evidence"])
                        != runtime_evidence(&f["runtime_evidence"]))
        {
            return Err(error(
                ErrorCode::InvalidSchema,
                "calibration is outside the evaluation preflight contract",
            ));
        }
        Ok(verified)
    }

    pub fn progress(&self, input: &Value) -> Result<Value> {
        let pass = &input["pass"];
        let rows = if input["rows"].is_null() {
            Some(0)
        } else {
            integer(&input["rows"], 0)
        };
        let cap = if self.manifest["operation"] == "preflight" {
            2
        } else {
            self.rows
        } * self.mode.passes().len() as u64;
        if !matches!(
            input["phase"].as_str(),
            Some("DOWNLOADING" | "LOADING_MODEL" | "EVALUATING" | "PAUSED" | "DELIVERING")
        ) || !pass.is_null()
            && !pass
                .as_str()
                .is_some_and(|p| self.mode.passes().contains(&p))
            || rows.is_none_or(|n| n > cap)
        {
            return Err(error(
                ErrorCode::InvalidSchema,
                "invalid evaluation progress",
            ));
        }
        let reason = input["reason"].as_str().map(|s| {
            let mut count = 0;
            s.chars()
                .take_while(|c| {
                    count += c.len_utf16();
                    count <= 100
                })
                .collect::<String>()
        });
        Ok(json!({"phase":input["phase"],"rows":rows,"pass":pass,"reason":reason}))
    }

    pub fn verify_receipt(&self, envelope: &[u8], worker: &PublicIdentity) -> Result<Value> {
        let proof = verify_envelope(envelope, worker)?;
        if proof.kind() != &EnvelopeKind::Record {
            return Err(error(
                ErrorCode::ForbiddenScope,
                "expected signed evaluation receipt record",
            ));
        }
        let data = serde_json::from_slice(proof.canonical_payload())
            .map_err(|_| error(ErrorCode::InvalidSchema, "invalid signed receipt"))?;
        self.normalize_receipt(&data)
    }

    fn normalize_receipt(&self, r: &Value) -> Result<Value> {
        let f = &self.manifest;
        const ID_FIELDS: [&str; 10] = [
            "assignment_id",
            "evaluation_id",
            "device_id",
            "model_sha256",
            "checkpoint_sha256",
            "validation_sha256",
            "dataset_manifest_sha256",
            "backend",
            "source_revision",
            "quantization",
        ];
        let invalid = || {
            error(
                ErrorCode::InvalidSchema,
                "evaluation receipt differs from the assignment",
            )
        };
        if f["operation"] != "evaluate"
            || r["status"] != "COMPLETE"
            || r["evaluation_mode"] != f["evaluation_mode"]
            || ID_FIELDS.iter().any(|k| r.get(k) != f.get(k))
            || r["runtime"] != f["memory_profile"]["runtime"]
        {
            return Err(invalid());
        }
        let mut ids: serde_json::Map<String, Value> = ID_FIELDS
            .into_iter()
            .chain(["evaluation_mode", "runtime"])
            .filter_map(|k| r.get(k).map(|value| (k.to_string(), value.clone())))
            .collect();
        if !f["runtime_evidence"].is_null() {
            let expected = f
                .get("rows_sha256")
                .filter(|v| !v.is_null())
                .unwrap_or(&f["validation_sha256"]);
            if r["split"] != json!(self.split) || &r["rows_sha256"] != expected {
                return Err(invalid());
            }
            let ours = runtime_evidence(&r["runtime_evidence"]);
            if ours.is_none() || ours != runtime_evidence(&f["runtime_evidence"]) {
                return Err(error(
                    ErrorCode::RuntimeMismatch,
                    "loaded evaluation runtime differs",
                ));
            }
            for k in ["split", "rows_sha256", "runtime_evidence"] {
                ids.insert(k.into(), r[k].clone());
            }
        }
        let raw = r["passes"]
            .as_array()
            .filter(|v| v.len() == self.mode.passes().len())
            .ok_or_else(invalid)?;
        let mut passes = Vec::with_capacity(raw.len());
        for (pass, mode) in raw.iter().zip(self.mode.passes().iter().copied()) {
            if pass["mode"] != mode
                || integer(&pass["rows"], 1) != Some(self.rows)
                || integer(&pass["supervised_tokens"], 1) != Some(self.tokens)
            {
                return Err(error(
                    ErrorCode::TokenMismatch,
                    "evaluation token counts or pass order differ",
                ));
            }
            let finite = || {
                error(
                    ErrorCode::Nonfinite,
                    "evaluation logits or loss are not finite",
                )
            };
            let sum_nll = real(&pass["sum_nll"]).ok_or_else(finite)?;
            let nll = sum_nll / self.tokens as f64;
            let perplexity = nll.exp();
            if pass["finite_loss"] != true
                || pass["finite_logits"] == false
                || !perplexity.is_finite()
            {
                return Err(finite());
            }
            let elapsed_ms = real(&pass["elapsed_ms"]).ok_or_else(invalid)?;
            let compute_ms = real(&pass["compute_ms"])
                .filter(|n| *n <= elapsed_ms)
                .ok_or_else(invalid)?;
            let correct_tokens =
                optional_count(&pass["correct_tokens"], 0, self.tokens).ok_or_else(invalid)?;
            if !pass["finite_logits"].is_null() && pass["finite_logits"] != true {
                return Err(invalid());
            }
            passes.push(Pass {
                mode: mode.into(),
                rows: self.rows,
                supervised_tokens: self.tokens,
                sum_nll,
                nll,
                perplexity,
                correct_tokens,
                token_accuracy: correct_tokens.map(|n| n as f64 / self.tokens as f64),
                elapsed_ms,
                compute_ms,
                finite_loss: true,
                finite_logits: pass["finite_logits"].as_bool(),
            });
        }
        let compute = passes.iter().map(|p| p.compute_ms).sum::<f64>();
        let wall = real(&r["wall_ms"]).ok_or_else(invalid)?;
        let model_load = real(&r["model_load_ms"]).ok_or_else(invalid)?;
        let memory = r["memory_pressure"]
            .as_str()
            .filter(|s| matches!(*s, "normal" | "warning" | "unavailable"))
            .ok_or_else(invalid)?;
        let allocator =
            optional_count(&r["allocator_peak_bytes"], 1, MAX_SAFE_INTEGER).ok_or_else(invalid)?;
        let process =
            optional_count(&r["process_peak_bytes"], 1, MAX_SAFE_INTEGER).ok_or_else(invalid)?;
        let events = r["governor_events"]
            .as_array()
            .filter(|v| {
                v.len() <= 128
                    && v.iter().all(|e| {
                        real(&e["at_ms"]).is_some_and(|n| n <= wall)
                            && matches!(
                                e["kind"].as_str(),
                                Some("paused" | "resumed" | "throttled")
                            )
                            && e["reason"]
                                .as_str()
                                .is_some_and(|reason| reason.encode_utf16().count() <= 100)
                    })
            })
            .ok_or_else(invalid)?;
        if wall < compute + model_load {
            return Err(invalid());
        }
        let tokens = self.tokens * passes.len() as u64;
        let throughput = |ms: f64| {
            if ms > 0.0 {
                Some(1000.0 * tokens as f64 / ms)
            } else {
                None
            }
        };
        let raw_logits = passes
            .iter()
            .all(|p| p.finite_logits == Some(true))
            .then_some(true);
        let fields = json!({"status":"COMPLETE","passes":passes,"actual_rows":self.rows,"supervised_tokens":tokens,
            "wall_ms":wall,"model_load_ms":model_load,"compute_ms":compute,"tokens_per_second":throughput(compute),
            "end_to_end_tokens_per_second":throughput(wall),"allocator_peak_bytes":allocator,"process_peak_bytes":process,
            "memory_pressure":memory,"governor_events":events,"finite_loss":true,"finite_logits":raw_logits});
        ids.extend(
            fields
                .as_object()
                .expect("evaluation fields object")
                .clone(),
        );
        Ok(Value::Object(ids))
    }
}

fn optional_count(value: &Value, min: u64, max: u64) -> Option<Option<u64>> {
    if value.is_null() {
        Some(None)
    } else {
        integer(value, min).filter(|n| *n <= max).map(Some)
    }
}

#[derive(Debug, Serialize)]
pub struct Calibration {
    id: Sha256Digest,
    profile_key: Sha256Digest,
    record: Value,
}

impl Calibration {
    pub fn id(&self) -> Sha256Digest {
        self.id
    }

    pub fn profile_key(&self) -> Sha256Digest {
        self.profile_key
    }

    pub fn record(&self) -> &Value {
        &self.record
    }
}

pub fn verify_calibration(
    envelope: &[u8],
    worker: &PublicIdentity,
    device: &str,
    now: Timestamp,
) -> Result<Calibration> {
    let proof = verify_envelope(envelope, worker)?;
    if proof.kind() != &EnvelopeKind::Record {
        return Err(error(
            ErrorCode::BadSignature,
            "expected a signed calibration record",
        ));
    }
    let record: Value = serde_json::from_slice(proof.canonical_payload())
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid calibration record"))?;
    let p = &record["profile"];
    if record["version"] != 1
        || record["method"] != "fusion-evaluation-cold-warm-v1"
        || p["device_id"] != device
    {
        return Err(error(
            ErrorCode::BadSignature,
            "evaluation calibration has the wrong signed identity",
        ));
    }
    let invalid = || {
        error(
            ErrorCode::InvalidSchema,
            "invalid evaluation memory calibration",
        )
    };
    let at = integer(&record["recorded_at"], 1).ok_or_else(invalid)?;
    let until = integer(&record["expires_at"], 1).ok_or_else(invalid)?;
    let samples = record["samples"]
        .as_array()
        .filter(|v| v.len() == 2)
        .ok_or_else(invalid)?;
    if p["purpose"] != "fusion-evaluation"
        || p["version"] != 1
        || digest(&p["model_sha256"]).is_none()
        || Mode::parse(&p["evaluation"]["mode"]).is_none()
        || !matches!(p["backend"].as_str(), Some("cuda" | "mlx"))
        || p.get("hardware")
            .is_some_and(|binding| p["backend"] != "cuda" || !valid_cuda_hardware(binding))
        || normal_runtime(&p["runtime"]).is_none()
        || at > now.get().saturating_add(2000)
        || until <= now.get()
        || until <= at
        || until - at > 7 * DAY
    {
        return Err(invalid());
    }
    for (i, residency) in ["cold", "warm"].into_iter().enumerate() {
        let s = &samples[i];
        let pressure = s["memory_pressure"].as_str();
        if s["residency"] != residency
            || p["residency"][i] != residency
            || !matches!(pressure, Some("normal" | "unavailable"))
            || p["backend"] == "mlx" && pressure != Some("normal")
            || integer(&s["allocator_peak_bytes"], 1).is_none()
            || !bounded_sample(
                s,
                "system_available_start_bytes",
                "system_available_min_bytes",
                0,
            )
            || !bounded_sample(s, "process_peak_bytes", "process_baseline_bytes", 1)
        {
            return Err(invalid());
        }
    }
    Ok(Calibration {
        id: sha256(proof.canonical_payload()),
        profile_key: sha256(&canonical(p, LIMIT)?),
        record,
    })
}

fn bounded_sample(data: &Value, upper: &str, lower: &str, minimum: u64) -> bool {
    matches!((integer(&data[upper],1),integer(&data[lower],minimum)),(Some(upper),Some(lower)) if lower<=upper)
}

pub struct ApprovedCalibration<'a> {
    pub proof: &'a Calibration,
    pub trusted_at: Timestamp,
}

#[derive(Debug, Serialize)]
pub struct WorkingSet {
    pub additional_bytes: u64,
    pub margin_bytes: u64,
    pub working_set_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct UnifiedRequirements {
    pub version: u8,
    pub cold: WorkingSet,
    pub warm: Option<WorkingSet>,
}

#[derive(Debug, Serialize)]
pub struct Requirements {
    pub ram_bytes: u64,
    pub vram_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unified_memory: Option<UnifiedRequirements>,
}

/// The trust timestamp comes from the local administrator registry. A signed
/// Worker measurement alone has no authority to change admission requirements.
pub fn requirements(
    assignment: &Assignment,
    calibration: Option<ApprovedCalibration<'_>>,
    now: Timestamp,
) -> Result<Requirements> {
    plan_requirements(assignment.manifest(), calibration.map(|proof| (proof, now)))
}

/// Conservative evaluation-only estimate for a locally verified model plan.
pub fn uncalibrated_requirements(plan: &Value) -> Result<Requirements> {
    plan_requirements(plan, None)
}

fn plan_requirements(
    f: &Value,
    calibration: Option<(ApprovedCalibration<'_>, Timestamp)>,
) -> Result<Requirements> {
    if !matches!(f["backend"].as_str(), Some("cuda" | "mlx")) {
        return Err(error(
            ErrorCode::InvalidSchema,
            "unsupported evaluation backend",
        ));
    }
    let footprint = &f["footprint"];
    let field = |key, min| {
        integer(&footprint[key], min)
            .ok_or_else(|| error(ErrorCode::InvalidSchema, "missing evaluation footprint"))
    };
    let (model, adapter, width, intermediate, vocab) = (
        field("model_bytes", 1)?,
        field("adapter_bytes", 0)?,
        field("width", 1)?,
        field("intermediate", 1)?,
        field("vocab", 1)?,
    );
    let context = integer(&f["context"], 2)
        .filter(|n| *n <= 8192)
        .ok_or_else(|| error(ErrorCode::InvalidSchema, "invalid evaluation context"))?;
    let dimension = |n: u64| u128::from(n);
    let buffers = 4
        * dimension(context)
        * (3 * dimension(vocab) + 12 * dimension(width) + 3 * dimension(intermediate))
        + 4 * dimension(width) * dimension(intermediate);
    let guard = |n: u128| {
        u64::try_from(n)
            .ok()
            .filter(|n| *n <= MAX_SAFE_INTEGER)
            .ok_or_else(|| {
                error(
                    ErrorCode::InvalidSchema,
                    "evaluation memory estimate overflow",
                )
            })
    };
    let buffer = guard(buffers)?;
    let cold_estimate =
        guard(dimension(model) + dimension(adapter) + buffers + 512 * u128::from(MIB))?;
    let margin = |n: u64| (512 * MIB).max((0.20 * n as f64).ceil() as u64);
    let samples = if let Some((approved, now)) = calibration {
        let proof = approved.proof;
        if approved.trusted_at.get() == 0
            || approved.trusted_at > now
            || proof.record["expires_at"]
                .as_u64()
                .is_none_or(|end| end <= now.get())
            || proof.profile_key != sha256(&canonical(&f["memory_profile"], LIMIT)?)
        {
            return Err(error(
                ErrorCode::PreflightFailed,
                "evaluation calibration is not trusted for this profile",
            ));
        }
        proof.record["samples"].as_array().map(Vec::as_slice)
    } else {
        None
    };
    let sample = |s: &Value, k: &str| s[k].as_u64().expect("validated memory calibration sample");
    let ram_and_vram = if f["backend"] == "mlx" {
        let plan = |s: &Value, cold: bool| -> Result<WorkingSet> {
            let top = sample(s, "allocator_peak_bytes").max(sample(s, "process_peak_bytes"));
            let additional_bytes = adapter
                .max(buffer)
                .max(sample(s, "process_peak_bytes") - sample(s, "process_baseline_bytes"))
                .max(
                    sample(s, "system_available_start_bytes")
                        - sample(s, "system_available_min_bytes"),
                )
                .max(if cold { top } else { 0 });
            let margin_bytes = margin(top);
            let working_set_bytes =
                guard(dimension(top.max(additional_bytes)) + dimension(margin_bytes))?;
            Ok(WorkingSet {
                additional_bytes,
                margin_bytes,
                working_set_bytes,
            })
        };
        let (cold, warm) = match samples {
            Some(s) => (plan(&s[0], true)?, Some(plan(&s[1], false)?)),
            None => (
                WorkingSet {
                    additional_bytes: cold_estimate,
                    margin_bytes: 0,
                    working_set_bytes: cold_estimate,
                },
                None,
            ),
        };
        let ram_bytes = guard(dimension(cold.additional_bytes) + dimension(cold.margin_bytes))?;
        Requirements {
            ram_bytes,
            vram_bytes: 0,
            unified_memory: Some(UnifiedRequirements {
                version: 1,
                cold,
                warm,
            }),
        }
    } else {
        let peak = |k: &str| samples.map_or(0, |s| sample(&s[0], k).max(sample(&s[1], k)));
        let process = peak("process_peak_bytes");
        let allocator = peak("allocator_peak_bytes");
        let model_and_adapter = guard(dimension(model) + dimension(adapter))?;
        let ram_bytes = guard(
            (1024 * u128::from(MIB) + 2 * dimension(adapter))
                .max(dimension(process) + dimension(margin(process))),
        )?;
        let vram_bytes = if samples.is_some() {
            guard(dimension(model_and_adapter.max(allocator)) + dimension(margin(allocator)))?
        } else {
            cold_estimate
        };
        Requirements {
            ram_bytes,
            vram_bytes,
            unified_memory: None,
        }
    };
    Ok(ram_and_vram)
}

#[derive(Deserialize)]
pub struct ValidationScore {
    pub split: Split,
    pub tokens: u64,
    pub nll_sum: f64,
}

#[derive(Deserialize)]
pub struct ValidationReference {
    pub passed: bool,
    pub dataset_sha256: Sha256Digest,
    pub candidate_nll: f64,
}

#[derive(Serialize)]
pub struct Assessment {
    dataset_sha256: Sha256Digest,
    control_nll: f64,
    candidate_nll: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_candidate_nll: Option<f64>,
    passed: bool,
}

impl Assessment {
    pub fn passed(&self) -> bool {
        self.passed
    }

    pub fn dataset(&self) -> Sha256Digest {
        self.dataset_sha256
    }
}

pub fn quality_gate(
    rule: &QualityRule,
    dataset: Sha256Digest,
    train: Sha256Digest,
    expected_tokens: u64,
    control: &ValidationScore,
    candidate: &ValidationScore,
    references: &[ValidationReference],
) -> Result<Assessment> {
    if control.split != Split::Validation
        || candidate.split != Split::Validation
        || dataset == train
    {
        return Err(error(
            ErrorCode::ForbiddenScope,
            "quality gate requires a separate Validation split",
        ));
    }
    if expected_tokens == 0
        || expected_tokens > MAX_SAFE_INTEGER
        || control.tokens != expected_tokens
        || candidate.tokens != expected_tokens
    {
        return Err(error(
            ErrorCode::TokenMismatch,
            "Validation supervised token counts differ",
        ));
    }
    if !control.nll_sum.is_finite()
        || control.nll_sum <= 0.0
        || !candidate.nll_sum.is_finite()
        || candidate.nll_sum <= 0.0
    {
        return Err(error(
            ErrorCode::Nonfinite,
            "Validation loss is not finite and positive",
        ));
    }
    if rule.metric != "validation_nll"
        || !rule.require_all_slots
        || !rule.exact_tokens
        || rule.frozen_tensors != "unchanged"
        || !(0.0..1.0).contains(&rule.min_relative_improvement)
        || !(0.0..=1.0).contains(&rule.max_relative_perplexity_growth)
    {
        return Err(error(
            ErrorCode::InvalidSchema,
            "invalid pinned Validation quality gate",
        ));
    }
    let control_nll = control.nll_sum / control.tokens as f64;
    let candidate_nll = candidate.nll_sum / candidate.tokens as f64;
    let max_candidate_nll = references
        .iter()
        .filter(|r| r.passed && r.dataset_sha256 == dataset && r.candidate_nll.is_finite())
        .map(|r| r.candidate_nll)
        .reduce(f64::min)
        .map(|n| n + rule.max_relative_perplexity_growth.ln_1p());
    if max_candidate_nll.is_some_and(|n| !n.is_finite() || n <= 0.0) {
        return Err(error(ErrorCode::InvalidSchema, "invalid regression limit"));
    }
    let passed = candidate_nll <= control_nll * (1.0 - rule.min_relative_improvement)
        && max_candidate_nll.is_none_or(|n| candidate_nll <= n);
    Ok(Assessment {
        dataset_sha256: dataset,
        control_nll,
        candidate_nll,
        max_candidate_nll,
        passed,
    })
}
