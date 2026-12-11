//! Expert Fusion training estimates and signed MLX calibration, separate from
//! Evaluation requirements and from backend-local step permits.
use crate::{
    canonical, error,
    evaluation::{Requirements, UnifiedRequirements, WorkingSet, admission, runtime_evidence},
    registry::{LocalOptimizer, Spec},
};
use kvalah_core::{ErrorCode, MAX_SAFE_INTEGER, Result, Sha256Digest, Timestamp};
use kvalah_protocol::hash::sha256;
use kvalah_security::{EnvelopeKind, PublicIdentity, verify_envelope};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

const MIB: u64 = 1 << 20;
const MAX_EVIDENCE: usize = 64 * 1024;
const CALIBRATION_TTL: u64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Backend {
    Cuda,
    Mlx,
    TorchCpuTest,
}

impl Backend {
    fn registry(self) -> &'static str {
        match self {
            Self::Cuda => "cuda-nf4",
            Self::Mlx => "mlx",
            Self::TorchCpuTest => "torch-cpu",
        }
    }
}

#[derive(Default, Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelLayout {
    pub text_parameters: Option<u64>,
    pub vocab: Option<u64>,
    pub intermediate: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct Footprint {
    pub backbone: u64,
    pub weights: u64,
    pub gradients: u64,
    pub optimizer: u64,
    pub activations: u64,
    pub temporary: u64,
    pub ram: u64,
    pub vram: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unified_memory: Option<UnifiedRequirements>,
}

fn bytes(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| *n <= MAX_SAFE_INTEGER)
}

fn size(n: u128) -> Result<u64> {
    if n > u128::from(MAX_SAFE_INTEGER) {
        return Err(error(
            ErrorCode::TooLarge,
            "training footprint exceeds the exact byte range",
        ));
    }
    Ok(n as u64)
}

pub fn estimate(
    expert: &Spec,
    backend: Backend,
    context: u64,
    layout: ModelLayout,
    mask: Option<&[String]>,
) -> Result<Footprint> {
    let invalid = || error(ErrorCode::InvalidSchema, "invalid training footprint");
    let int = u128::from;
    if !(2..=8192).contains(&context)
        || expert.layers.is_empty()
        || expert.base.width == 0
        || expert.base.layers == 0
        || expert.base.parameters == 0
    {
        return Err(invalid());
    }
    let width = int(expert.base.width);
    let expert_inner = expert
        .tensors
        .iter()
        .find(|t| t.name.ends_with(".gate.weight"))
        .and_then(|t| t.shape.first())
        .copied()
        .or(expert.rank)
        .ok_or_else(invalid)?;
    let inner = int(expert_inner);
    let text = layout.text_parameters.unwrap_or(expert.base.parameters);
    let vocab = int(layout.vocab.unwrap_or(131_072));
    let base_inner = int(layout.intermediate.unwrap_or(expert.base.width * 4));
    if text > expert.base.parameters
        || text == 0
        || vocab == 0
        || base_inner == 0
        || base_inner > 131_072
        || vocab > 1_048_576
    {
        return Err(invalid());
    }
    let dense = int(text).min(2 * vocab * width);
    let quantized = backend != Backend::TorchCpuTest;
    let baseline = if quantized {
        ((int(text) - dense) as f64 * 0.65
            + (int(expert.base.parameters - text) + dense) as f64 * 2.0)
            .ceil() as u128
    } else {
        int(expert.base.parameters) * 4
    };
    let backbone = baseline;
    let declared = mask.map(<[String]>::len);
    let mask = mask.map(|m| m.iter().map(String::as_str).collect::<BTreeSet<_>>());
    let active = expert
        .tensors
        .iter()
        .filter(|t| t.trainable && mask.as_ref().is_none_or(|m| m.contains(t.name.as_str())))
        .collect::<Vec<_>>();
    if active.is_empty() || declared.is_some_and(|n| n != active.len()) {
        return Err(error(
            ErrorCode::InvalidTensor,
            "training mask references unknown or frozen tensors",
        ));
    }
    let gradients = active
        .iter()
        .map(|t| t.shape.iter().map(|n| int(*n)).product::<u128>() * 4)
        .sum::<u128>();
    let adam = matches!(expert.training.optimizer, LocalOptimizer::Adamw);
    let optimizer = if adam { 2 * gradients } else { 0 };
    let first = active
        .iter()
        .filter_map(|t| t.name.split('.').nth(1)?.parse::<u64>().ok())
        .min()
        .or_else(|| expert.layers.iter().copied().min())
        .ok_or_else(invalid)?;
    if first >= expert.base.layers {
        return Err(invalid());
    }
    let depth = int(expert.base.layers - first);
    let activations = 4
        * int(context)
        * (depth * (10 * width + 6 * base_inner)
            + expert.layers.len() as u128 * (4 * inner + 2 * width)
            + 3 * vocab);
    let temporary = int(256 * MIB)
        + (if quantized { 2 * base_inner * width } else { 0 }).max(4 * inner * width)
        + if adam { gradients } else { 0 };
    let weights = int(expert.bytes);
    let work = backbone + weights + gradients + optimizer + activations + temporary;
    let staging = int(2048 * MIB) + 2 * weights + gradients;
    Ok(Footprint {
        backbone: size(backbone)?,
        weights: size(weights)?,
        gradients: size(gradients)?,
        optimizer: size(optimizer)?,
        activations: size(activations)?,
        temporary: size(temporary)?,
        ram: size(staging + if backend == Backend::Cuda { 0 } else { work })?,
        vram: if backend == Backend::Cuda {
            size(work)?
        } else {
            0
        },
        unified_memory: None,
    })
}

pub struct Request<'a> {
    pub expert: &'a Spec,
    pub backend: Backend,
    pub model: Sha256Digest,
    pub context: u64,
    pub steps: u64,
    pub layout: ModelLayout,
    pub mask: Option<&'a [String]>,
    pub train_bytes: u64,
    pub weight_bytes: u64,
    pub result_bytes: u64,
}

fn profile_text(input: &Value) -> Option<&str> {
    input
        .as_str()
        .filter(|s| !s.is_empty() && s.encode_utf16().count() <= 100 && !s.chars().any(|c| c < ' '))
}

fn normalize_mlx(p: &Value) -> Result<Value> {
    let t = &p["training"];
    let adam = t["optimizer"] == "adamw";
    let context = bytes(&p["context"]);
    let layers = bytes(&t["local_steps"]);
    let accumulation = bytes(&t["grad_accum"]);
    let rt = &p["runtime"];
    let invalid = || {
        error(
            ErrorCode::InvalidSchema,
            "invalid Native MLX training calibration profile",
        )
    };
    let hash = |name: &str| {
        p[name]
            .as_str()
            .and_then(|s| s.parse::<Sha256Digest>().ok())
    };
    if profile_text(&p["device"]).is_none()
        || p["backend"] != "mlx"
        || p["variant"] != "mlx-4bit"
        || p["quantization"] != "mlx-affine-4bit-g64"
        || profile_text(&p["revision"]).is_none()
        || profile_text(&p["precision"]).is_none()
        || context.is_none_or(|n| !(2..=8192).contains(&n))
        || layers.is_none_or(|n| !(1..=10_000).contains(&n))
        || accumulation.is_none_or(|n| !(1..=128).contains(&n))
        || t["lr"].as_f64().is_none_or(|n| !(n > 0.0 && n <= 1.0))
        || t["clip"].as_f64().is_none_or(|n| !(n > 0.0 && n <= 100.0))
        || !(adam || t["optimizer"] == "sgd")
        || ["digest", "architecture", "schema"]
            .iter()
            .any(|k| hash(k).is_none())
        || rt["os"] != "darwin"
        || ["os_version", "mlx", "python", "sidecar", "kvalah"]
            .iter()
            .any(|k| profile_text(&rt[k]).is_none())
    {
        return Err(invalid());
    }
    let mask = if p["mask"].is_null() {
        None
    } else {
        let source = p["mask"]
            .as_array()
            .filter(|v| (1..=4096).contains(&v.len()))
            .ok_or_else(invalid)?;
        let sorted = source
            .iter()
            .map(|v| profile_text(v).ok_or_else(invalid))
            .collect::<Result<BTreeSet<_>>>()?;
        if sorted.len() != source.len() {
            return Err(invalid());
        }
        Some(sorted)
    };
    let mut training = json!({"optimizer":t["optimizer"],"lr":t["lr"],"clip":t["clip"],"local_steps":layers,"grad_accum":accumulation});
    if adam {
        training["betas"] = json!([0.9, 0.999]);
        training["eps"] = json!(1e-8);
        training["weight_decay"] = json!(0.01);
        training["bias_correction"] = json!(true);
    }
    let mut out = json!({"device":p["device"],"backend":"mlx","digest":p["digest"],"precision":p["precision"],
        "runtime":{"os":"darwin","os_version":rt["os_version"],"mlx":rt["mlx"],"python":rt["python"],"sidecar":rt["sidecar"],
            "kvalah":rt["kvalah"],"torch":profile_text(&rt["torch"])},
        "variant":"mlx-4bit","revision":p["revision"],"architecture":p["architecture"],"schema":p["schema"],
        "quantization":p["quantization"],"context":context,"training":training,"mask":mask});
    if let Some(digest) = hash("runtime_fingerprint") {
        out["runtime_fingerprint"] = json!(digest);
    }
    Ok(out)
}

pub fn mlx_profile(request: &Request<'_>, device: &Value) -> Result<Value> {
    let c = &device["capabilities"];
    let variant = c["variants"]
        .as_array()
        .and_then(|v| v.iter().find(|v| v["files_digest"] == json!(request.model)))
        .map(|v| &v["variant_id"]);
    let mut training = json!(request.expert.training);
    training["local_steps"] = json!(request.steps);
    let layout = json!({"device":device["id"],"backend":"mlx","digest":request.model,"precision":c["precision"],
        "runtime":c["runtime"],"runtime_fingerprint":c["runtime_check"]["evidence"]["fingerprint"],
        "variant":variant,"revision":request.expert.base.revision,"architecture":request.expert.base.architecture_sha256,
        "schema":request.expert.schema_sha256,"quantization":"mlx-affine-4bit-g64","context":request.context,
        "training":training,"mask":request.mask});
    normalize_mlx(&layout)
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

pub fn verify_mlx(
    envelope: &Value,
    worker: &PublicIdentity,
    device: &str,
    now: Timestamp,
) -> Result<Calibration> {
    let raw = canonical(envelope, MAX_EVIDENCE)?;
    let signed = verify_envelope(&raw, worker)?;
    if signed.kind() != &EnvelopeKind::Record {
        return Err(error(
            ErrorCode::BadSignature,
            "expected a signed MLX memory record",
        ));
    }
    let data: Value = serde_json::from_slice(signed.canonical_payload())
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid MLX memory record"))?;
    let invalid = || {
        error(
            ErrorCode::InvalidSchema,
            "invalid Native MLX training calibration",
        )
    };
    let profile = normalize_mlx(&data["profile"])?;
    let start = bytes(&data["recorded_at"]).ok_or_else(invalid)?;
    let end = bytes(&data["expires_at"]).ok_or_else(invalid)?;
    if data["version"] != 1
        || data["method"] != "darwin-task-vm-info-v1"
        || profile["device"] != device
        || start > now.get() + 2000
        || end <= now.get()
        || end <= start
        || end - start > CALIBRATION_TTL
    {
        return Err(invalid());
    }
    let samples = data["samples"]
        .as_array()
        .filter(|s| s.len() == 2)
        .ok_or_else(invalid)?;
    let names = [
        "baseline_footprint_bytes",
        "model_loaded_footprint_bytes",
        "installed_footprint_bytes",
        "peak_footprint_bytes",
        "additional_peak_bytes",
        "mlx_baseline_active_bytes",
        "mlx_active_bytes",
        "mlx_cache_bytes",
        "mlx_peak_bytes",
        "system_available_start_bytes",
        "system_available_min_bytes",
    ];
    let mut stable = Vec::new();
    for (residency, s) in ["cold", "warm"].into_iter().zip(samples) {
        let values = names.map(|n| bytes(&s[n]));
        let [
            Some(base),
            Some(model),
            Some(installed),
            Some(peak),
            Some(add),
            Some(mlx_base),
            Some(_),
            Some(_),
            Some(mlx_peak),
            Some(ram),
            Some(min_ram),
        ] = values
        else {
            return Err(invalid());
        };
        if s["residency"] != residency
            || s["pressure"] != "normal"
            || base == 0
            || mlx_peak == 0
            || peak < base.max(model).max(installed)
            || min_ram > ram
            || add
                < (peak - base)
                    .max(mlx_peak.saturating_sub(mlx_base))
                    .max(ram - min_ram)
        {
            return Err(invalid());
        }
        let mut data = json!({"residency":residency,"pressure":"normal"});
        for name in names {
            data[name] = s[name].clone();
        }
        stable.push(data);
    }
    let record = json!({"version":1,"method":"darwin-task-vm-info-v1","profile":profile,"recorded_at":start,"expires_at":end,"samples":stable});
    let id = sha256(&canonical(&record, MAX_EVIDENCE)?);
    Ok(Calibration {
        id,
        profile_key: sha256(&canonical(&profile, MAX_EVIDENCE)?),
        record,
    })
}

fn unified(estimated: &Footprint, calibrated: Option<&Calibration>) -> Result<UnifiedRequirements> {
    if let Some(c) = calibrated {
        let plan = |i: usize| -> Result<WorkingSet> {
            let s = &c.record["samples"][i];
            let n = |name| s[name].as_u64().expect("verified MLX memory reading");
            let top = n("peak_footprint_bytes");
            let margin = (512 * MIB).max((0.20 * top as f64).ceil() as u64);
            let floor = estimated.weights + estimated.gradients + estimated.optimizer;
            let additional =
                n("additional_peak_bytes")
                    .max(floor)
                    .max(if i == 0 { top } else { 0 });
            Ok(WorkingSet {
                additional_bytes: additional,
                margin_bytes: margin,
                working_set_bytes: size(
                    u128::from(top.max(n("mlx_peak_bytes"))) + u128::from(margin),
                )?,
            })
        };
        return Ok(UnifiedRequirements {
            version: 1,
            cold: plan(0)?,
            warm: Some(plan(1)?),
        });
    }
    Ok(UnifiedRequirements {
        version: 1,
        cold: WorkingSet {
            additional_bytes: estimated.ram,
            margin_bytes: 0,
            working_set_bytes: estimated.ram,
        },
        warm: None,
    })
}

#[derive(Debug, Serialize)]
pub struct Decision {
    pub code: Option<&'static str>,
    pub required: Value,
    pub available: Value,
    pub footprint: Footprint,
    pub profile: Option<Value>,
}

pub fn assess(
    request: &Request<'_>,
    device: &Value,
    calibration: Option<(&Calibration, Timestamp)>,
    now: Timestamp,
    busy: bool,
    payload_budget: Option<u64>,
) -> Result<Decision> {
    let m = &device["metrics"];
    let c = &device["capabilities"];
    let state = &device["status"];
    let raw = &c["runtime_check"]["evidence"];
    let mlx = request.backend == Backend::Mlx;
    let cuda = request.backend == Backend::Cuda;
    // Legacy q/v peaks are diagnostic. They carry no exact Fusion workload binding.
    let legacy_peak = bytes(&c["preflight_peak_bytes"]).filter(|n| *n > 0);
    let mut footprint = estimate(
        request.expert,
        request.backend,
        request.context,
        request.layout,
        request.mask,
    )?;
    let profile = if mlx {
        mlx_profile(request, device).ok()
    } else {
        None
    };
    let calibrated = if let Some((proof, trusted_at)) = calibration {
        let key = profile
            .as_ref()
            .map(|p| canonical(p, MAX_EVIDENCE).map(|b| sha256(&b)))
            .transpose()?;
        if trusted_at.get() == 0
            || trusted_at > now
            || bytes(&proof.record["expires_at"]).is_none_or(|v| v <= now.get())
            || key != Some(proof.profile_key)
        {
            return Err(error(
                ErrorCode::PreflightFailed,
                "training calibration does not match the trusted profile",
            ));
        }
        Some(proof)
    } else {
        None
    };
    if mlx {
        footprint.unified_memory = Some(unified(&footprint, calibrated)?);
    }
    let budget = admission::Unified::from_metrics(&m["unified_memory"]);
    let warm = m["resident_model"] == 1 && m["resident_model_digest"] == json!(request.model);
    let resident = bytes(&m["fusion_resident_bytes"])
        .unwrap_or(0)
        .min(footprint.backbone);
    let bound_gpu = c["cuda_device_uuid"]
        .as_str()
        .is_some_and(|id| m["cuda_device_uuid"] == id);
    let bound_runtime = raw["fingerprint"]
        .as_str()
        .is_some_and(|id| m["resident_runtime_fingerprint"] == id);
    let credit = if cuda && warm && bound_gpu && bound_runtime {
        resident
    } else {
        0
    };
    let vram = admission::vram(m, c);
    let fit = if mlx {
        let needs = Requirements {
            ram_bytes: footprint.ram,
            vram_bytes: 0,
            unified_memory: footprint.unified_memory.take(),
        };
        let decision = admission::fit(&needs, m, None, budget.as_ref(), warm, 0);
        footprint.unified_memory = needs.unified_memory;
        Some(decision)
    } else {
        None
    };
    let ram_need = footprint.ram;
    let vram_need = footprint.vram.saturating_sub(credit);
    let temp = m["temperature_c"].as_f64().filter(|v| v.is_finite());
    let ram = m["ram_available_bytes"]
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0);
    let ram_budget = spendable(ram, &m["fusion_ram_reserve_bytes"]);
    let vram_budget = spendable(vram, &m["fusion_vram_reserve_bytes"]);
    let disk = bytes(&m["fusion_cache_bytes"]).unwrap_or(0);
    let traffic = bytes(&m["traffic_remaining"])
        .unwrap_or(0)
        .min(payload_budget.unwrap_or(u64::MAX));
    let transfer = size(
        u128::from(request.train_bytes)
            + u128::from(request.weight_bytes)
            + u128::from(request.result_bytes)
            + u128::from(MIB),
    )?;
    let age = device["heartbeat_age_ms"].as_f64();
    let fresh = |field: &str| {
        let part = m[field].as_f64();
        let transport = m["fusion_transport_age_ms"].as_f64();
        matches!((age,transport,part),(Some(a),Some(b),Some(c)) if a>=0.0&&b>=0.0&&c>=0.0&&a+b+c<=20_000.0)
    };
    let threshold = m["fusion_temp_limit"].as_f64().unwrap_or(80.0);
    let runtime = serde_json::to_value(request.backend)
        .map_err(|_| error(ErrorCode::InvalidSchema, "invalid backend"))?;
    let code = if device["state"] != "active" {
        Some("DEVICE_NOT_APPROVED")
    } else if state["drain"] == true {
        Some("DEVICE_DRAINED")
    } else if age.is_none() {
        Some("DEVICE_OFFLINE")
    } else if device["online"] != true || age.is_some_and(|n| n > 90_000.0) {
        Some("HEARTBEAT_EXPIRED")
    } else if m["fusion_opt_in"] != 1 {
        Some("FUSION_DISABLED")
    } else if c["backend"] != runtime
        || !request
            .expert
            .runtimes
            .iter()
            .any(|r| r == request.backend.registry())
        || request.mask.is_some() && m["fusion_masked_training"] != 1
    {
        Some("BACKEND_INCOMPATIBLE")
    } else if !c["variants"]
        .as_array()
        .is_some_and(|v| v.iter().any(|m| m["files_digest"] == json!(request.model)))
    {
        Some("MODEL_DIGEST_MISMATCH")
    } else if c["preflight_ok"] != true {
        Some("PREFLIGHT_REQUIRED")
    } else if request.backend != Backend::TorchCpuTest
        && bytes(&c["preflight_max_length"]).unwrap_or(0) < request.context
    {
        Some("CONTEXT_UNSUPPORTED")
    } else if busy {
        Some("DEVICE_BUSY")
    } else if !fresh("ram_sample_age_ms")
        || cuda && !fresh("gpu_sample_age_ms")
        || cuda && c["cuda_device_uuid"].is_string() && !bound_gpu
        || !mlx && ram_budget.is_none()
        || cuda && vram_budget.is_none()
        || m.get("fusion_telemetry_version").is_some_and(|v| v != 1)
    {
        Some("TELEMETRY_STALE")
    } else if cuda && temp.is_none() {
        Some("TEMPERATURE_UNAVAILABLE")
    } else if temp.is_some_and(|v| v >= threshold)
        || matches!(
            state["blocking_reason"].as_str(),
            Some("temperature" | "thermal_state")
        )
    {
        Some("THERMAL_LIMIT")
    } else if cuda && vram_budget.is_some_and(|v| v < vram_need as f64) {
        Some("INSUFFICIENT_VRAM")
    } else if let Some(code) = fit.as_ref().and_then(|p| p.0) {
        Some(code)
    } else if !mlx && ram_budget.is_some_and(|v| v < ram_need as f64) {
        Some("INSUFFICIENT_RAM")
    } else if disk < transfer {
        Some("INSUFFICIENT_DISK")
    } else if traffic < transfer {
        Some("TRAFFIC_CAP")
    } else if state["eligible"] != true
        || m["fusion_duty_pct"].as_f64().is_none_or(|v| v <= 0.0)
        || !mlx
            && bytes(&m["fusion_worker_limit_bytes"])
                .is_some_and(|n| n < if cuda { footprint.vram } else { footprint.ram })
    {
        Some("RESOURCE_POLICY_BLOCKED")
    } else if c["fusion_reliable_v1"] != true
        || runtime_evidence(raw).is_none()
        || raw["backend"] != runtime
        || mlx && profile.is_none()
    {
        Some("RUNTIME_MISMATCH")
    } else {
        None
    };
    let required = json!({"ram_bytes":fit.as_ref().map_or(json!(ram_need),|p|p.1["required_bytes"].clone()),"vram_bytes":vram_need,
        "context":request.context,"disk_bytes":transfer,"traffic_bytes":transfer,"temperature_limit_c":threshold,
        "requirement_source":if calibrated.is_some() {"measured_profile"} else {"static_estimate"},
        "legacy_memory_observation":legacy_peak.map(|peak|json!({
            "source":"legacy_preflight","kind":"whole_workload_peak","bytes":peak,
            "memory":if cuda {"vram"} else {"ram"},
        })),
        "calibration":calibrated.map(|p|json!({"id":p.id,"verified":true})),"memory_fit":fit.map(|p|p.1)});
    let mut available = json!({"ram_bytes":if mlx{budget.as_ref().map(|b|b.available_bytes as f64)}else{ram},
        "vram_bytes":vram,"unified_memory":budget,"disk_bytes":disk,"traffic_bytes":traffic,"temperature_c":temp,"heartbeat_age_ms":age});
    if !mlx {
        available["ram_budget_bytes"] = json!(ram_budget);
        available["vram_budget_bytes"] = json!(vram_budget);
    }
    Ok(Decision {
        code,
        required,
        available,
        footprint,
        profile,
    })
}

fn spendable(free: Option<f64>, reserve: &Value) -> Option<f64> {
    let reserve = if reserve.is_null() {
        0
    } else {
        bytes(reserve)?
    };
    Some((free? - reserve as f64).max(0.0))
}
