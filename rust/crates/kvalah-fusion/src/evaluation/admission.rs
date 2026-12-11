use super::{ApprovedCalibration, Assignment, MIB, Requirements, integer, real, requirements};
use crate::error;
use kvalah_core::{ErrorCode, MAX_SAFE_INTEGER, Result, Timestamp};
use serde::Serialize;
use serde_json::{Value, json};

const SAMPLE_MAX_AGE_MS: f64 = 20_000.0;

#[derive(Debug, Serialize)]
pub struct Decision {
    pub code: Option<&'static str>,
    pub available: Value,
    pub required: Value,
}

#[derive(Serialize)]
pub(crate) struct Unified<'a> {
    version: u8,
    pub(crate) available_bytes: u64,
    reserve_bytes: u64,
    budget_bytes: u64,
    total_bytes: u64,
    pressure: &'a str,
    source: &'a str,
}

impl<'a> Unified<'a> {
    pub(crate) fn from_metrics(v: &'a Value) -> Option<Self> {
        let available = integer(&v["available_bytes"], 0)?;
        let reserve = integer(&v["reserve_bytes"], 0)?;
        let total = integer(&v["total_bytes"], 1)?;
        let pressure = v["pressure"].as_str()?;
        let source = v["source"].as_str()?;
        if v["version"] != 1
            || available > total
            || !matches!(pressure, "normal" | "warning" | "critical")
            || !matches!(source, "vm_stat" | "os.freemem")
        {
            return None;
        }
        Some(Self {
            version: 1,
            available_bytes: available,
            reserve_bytes: reserve,
            budget_bytes: available.saturating_sub(reserve),
            total_bytes: total,
            pressure,
            source,
        })
    }
}

pub(crate) fn vram(metrics: &Value, capabilities: &Value) -> Option<f64> {
    let total = metrics["vram_total_bytes"]
        .as_f64()
        .or_else(|| capabilities["memory_total_bytes"].as_f64());
    if let Some(free) = real(&metrics["vram_free_bytes"])
        && total.is_none_or(|total| free <= total)
    {
        return Some(free);
    }
    let used = real(&metrics["vram_used_bytes"])?;
    let total = total?;
    (used > 0.0 && used <= total).then_some(total - used)
}

pub(crate) fn fit(
    needs: &Requirements,
    metrics: &Value,
    gpu: Option<f64>,
    unified: Option<&Unified<'_>>,
    warm: bool,
    resident: u64,
) -> (Option<&'static str>, Value) {
    let raw_limit = &metrics["fusion_worker_limit_bytes"];
    let limit = integer(raw_limit, 0);
    let invalid_limit = !raw_limit.is_null() && limit.is_none();
    if let Some(memory) = &needs.unified_memory {
        let warm = memory.warm.as_ref().filter(|_| warm);
        let plan = warm.unwrap_or(&memory.cold);
        let required = plan.additional_bytes + plan.margin_bytes;
        if invalid_limit || required > MAX_SAFE_INTEGER {
            return (Some("TELEMETRY_STALE"), json!({"code":"TELEMETRY_STALE"}));
        }
        let code = match unified {
            None => Some("TELEMETRY_STALE"),
            Some(budget) if budget.pressure != "normal" => Some("RESOURCE_POLICY_BLOCKED"),
            Some(budget) if required > budget.budget_bytes => Some("INSUFFICIENT_RAM"),
            Some(budget)
                if plan.working_set_bytes
                    > budget
                        .total_bytes
                        .saturating_sub(budget.reserve_bytes)
                        .min(limit.unwrap_or(u64::MAX)) =>
            {
                Some("RESOURCE_POLICY_BLOCKED")
            }
            Some(_) => None,
        };
        let residency = if warm.is_some() { "warm" } else { "cold" };
        return (
            code,
            json!({"code":code,"required_bytes":required,"calibration_margin_bytes":plan.margin_bytes,
            "working_set_bytes":plan.working_set_bytes,"residency":residency}),
        );
    }
    let host = real(&metrics["ram_available_bytes"]);
    let ram_reserve = integer(&metrics["fusion_ram_reserve_bytes"], 0);
    let vram_reserve = integer(&metrics["fusion_vram_reserve_bytes"], 0);
    let credit = if warm {
        resident.min(needs.vram_bytes)
    } else {
        0
    };
    let expected_host = needs.ram_bytes + ram_reserve.unwrap_or(0);
    let expected_gpu = needs.vram_bytes - credit + vram_reserve.unwrap_or(0);
    let code = if host.is_none()
        || gpu.is_none()
        || ram_reserve.is_none()
        || vram_reserve.is_none()
        || invalid_limit
    {
        Some("TELEMETRY_STALE")
    } else if host.is_some_and(|bytes| bytes < expected_host as f64) {
        Some("INSUFFICIENT_RAM")
    } else if gpu.is_some_and(|bytes| bytes < expected_gpu as f64) {
        Some("INSUFFICIENT_VRAM")
    } else if limit.is_some_and(|bytes| needs.vram_bytes > bytes) {
        Some("RESOURCE_POLICY_BLOCKED")
    } else {
        None
    };
    let residency = if credit > 0 { "warm" } else { "cold" };
    (
        code,
        json!({"code":code,"required_bytes":expected_gpu,"required_ram_bytes":expected_host,
        "working_set_bytes":needs.vram_bytes,"residency":residency}),
    )
}

/// All telemetry comes from the Coordinator's enrolled device snapshot. The
/// Worker-supplied transport budget can only tighten the heartbeat limit.
pub fn assess(
    assignment: &Assignment,
    device: &Value,
    calibration: Option<ApprovedCalibration<'_>>,
    now: Timestamp,
    busy: bool,
    available_bytes: Option<u64>,
) -> Result<Decision> {
    let f = assignment.manifest();
    let m = &device["metrics"];
    let c = &device["capabilities"];
    let state = &device["status"];
    let age = real(&device["heartbeat_age_ms"]);
    let fresh = |sample| {
        age.zip(real(&m["fusion_transport_age_ms"]))
            .zip(real(&m[sample]))
            .is_some_and(|((age, transport), sample)| age + transport + sample <= SAMPLE_MAX_AGE_MS)
    };
    let temperature = real(&m["temperature_c"]);
    let vram = vram(m, c);
    let unified = Unified::from_metrics(&m["unified_memory"]);
    let calibration = calibration.filter(|_| f["operation"] == "evaluate");
    let calibration_id = calibration.as_ref().map(|approved| approved.proof.id);
    let required = requirements(assignment, calibration, now)?;
    let warm = f["operation"] == "evaluate"
        && m["resident_model"] == 1
        && m["evaluation_resident_digest"] == f["model_sha256"];
    let resident = integer(&f["footprint"]["model_bytes"], 1)
        .unwrap_or(0)
        .min(integer(&m["fusion_resident_bytes"], 0).unwrap_or(0));
    let (fit_code, details) = fit(&required, m, vram, unified.as_ref(), warm, resident);
    let bytes: u64 = f["artifacts"]
        .as_array()
        .expect("validated artifacts")
        .iter()
        .map(|part| part["bytes"].as_u64().expect("validated part length"))
        .sum();
    let disk = if f["operation"] == "preflight" && !f["checkpoint_sha256"].is_null() {
        integer(&f["footprint"]["adapter_bytes"], 0).unwrap_or(0) + MIB
    } else {
        bytes
    };
    let available_disk = real(&m["fusion_cache_bytes"]);
    let traffic = real(&m["traffic_remaining"])
        .unwrap_or(0.0)
        .min(available_bytes.map_or(f64::INFINITY, |n| n as f64));
    let matching_model = c["variants"].as_array().is_some_and(|models| {
        models.iter().any(|model| {
            model["files_digest"] == f["model_sha256"] && model["variant_id"] == f["model_variant"]
        })
    });
    let exact_runtime = f["runtime_evidence"].is_null()
        || c["fusion_reliable_v1"] == true
            && c["runtime_check"]["evidence"] == f["runtime_evidence"];
    let code = if device["state"] != "active" {
        Some("DEVICE_NOT_APPROVED")
    } else if state["drain"] == true {
        Some("DEVICE_DRAINED")
    } else if device["online"] != true {
        Some("DEVICE_OFFLINE")
    } else if c["fusion_evaluation_v1"] != true {
        Some("UNSUPPORTED_PROTOCOL")
    } else if c["backend"] != f["backend"] {
        Some("BACKEND_INCOMPATIBLE")
    } else if !matching_model {
        Some("MODEL_DIGEST_MISMATCH")
    } else if c["preflight_ok"] != true {
        Some("PREFLIGHT_REQUIRED")
    } else if integer(&c["preflight_max_length"], 0).unwrap_or(0)
        < f["context"].as_u64().expect("validated context")
    {
        Some("CONTEXT_UNSUPPORTED")
    } else if c["runtime"] != f["memory_profile"]["runtime"]
        || !exact_runtime
        || f["evaluation_hardware"] != c["evaluation_hardware"]
    {
        Some("RUNTIME_MISMATCH")
    } else if f["operation"] == "evaluate"
        && !f["evaluation_hardware"].is_null()
        && calibration_id.is_none()
    {
        Some("EVALUATION_PREFLIGHT_REQUIRED")
    } else if m["fusion_opt_in"] != 1 {
        Some("FUSION_DISABLED")
    } else if busy {
        Some("DEVICE_BUSY")
    } else if !fresh("ram_sample_age_ms") || f["backend"] == "cuda" && !fresh("gpu_sample_age_ms") {
        Some("TELEMETRY_STALE")
    } else if f["backend"] == "cuda" && temperature.is_none() {
        Some("TEMPERATURE_UNAVAILABLE")
    } else if temperature.is_some_and(|t| t >= m["fusion_temp_limit"].as_f64().unwrap_or(80.0)) {
        Some("THERMAL_LIMIT")
    } else if state["eligible"] != true || m["fusion_duty_pct"].as_f64().is_none_or(|n| n <= 0.0) {
        Some("RESOURCE_POLICY_BLOCKED")
    } else if fit_code.is_some() {
        fit_code
    } else if disk as f64 > available_disk.unwrap_or(0.0) {
        Some("INSUFFICIENT_DISK")
    } else if (bytes + 64 * 1024) as f64 > traffic {
        Some("TRAFFIC_CAP")
    } else {
        None
    };
    let mut required = serde_json::to_value(required).map_err(|_| {
        error(
            ErrorCode::InvalidSchema,
            "invalid evaluation memory requirement",
        )
    })?;
    required
        .as_object_mut()
        .expect("requirements object")
        .extend(details.as_object().expect("memory decision object").clone());
    required["artifact_bytes"] = json!(bytes);
    required["disk_bytes"] = json!(disk);
    required["calibration_id"] = json!(calibration_id);
    Ok(Decision {
        code,
        available: json!({"ram_bytes":m["ram_available_bytes"],"vram_bytes":vram,
            "unified_memory":unified,"heartbeat_age_ms":age,"temperature_c":temperature,
            "disk_bytes":available_disk,"traffic_bytes":traffic}),
        required,
    })
}
