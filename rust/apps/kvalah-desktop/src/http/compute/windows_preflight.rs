use super::{
    mlx_preflight::{FRESH_MS, Input, Recipe, poll_probe},
    participation::domain,
    preparation::{self, LocalContext, Model, Runtime},
    *,
};
use kvalah_core::ErrorCode;
use kvalah_fusion::{
    registry,
    training::{self, Backend, Footprint, ModelLayout},
};
use kvalah_governor::{Governor, Phase, Sensors};
use kvalah_platform::windows_sensors::{self, GpuSample, Memory, NvidiaGpu};
use kvalah_python::identity;
use kvalah_scheduler::{MemoryPressure, Workload};
use std::{collections::BTreeSet, time::Instant};

const RECORD: &str = "compute-local-cuda-preflight.json";
const GIB: f64 = (1u64 << 30) as f64;

fn host(at: u64, ram: Option<Memory>) -> Sensors {
    let activity = windows_sensors::activity();
    Sensors {
        on_battery: activity.on_battery,
        battery_pct: activity.battery_pct,
        idle_s: activity.idle_s,
        game: activity.game,
        fullscreen: activity.fullscreen,
        ram_available_bytes: ram.map(|v| v.available_bytes),
        ram_observed_at: ram.map(|_| at),
        memory_pressure: ram.map(|v| {
            if v.low {
                MemoryPressure::Critical
            } else {
                MemoryPressure::Normal
            }
        }),
        ..Sensors::default()
    }
}

pub(super) fn host_sensors() -> Sensors {
    let at = clock();
    host(at, windows_sensors::memory().ok())
}

fn telemetry() -> ApiError {
    domain(
        ErrorCode::MemoryTelemetry,
        "Fresh Windows CUDA memory or device telemetry is unavailable",
    )
}

#[derive(Clone, Copy)]
struct Sample {
    at: u64,
    ram: Memory,
    gpu: GpuSample,
}

fn current(device: &NvidiaGpu, governor: &mut Governor, started: Instant) -> ApiResult<Sample> {
    let at = clock();
    let instant = Instant::now();
    let ram = windows_sensors::memory().map_err(|_| telemetry())?;
    let gpu = device.sample().map_err(|_| telemetry())?;
    let mut sensors = host(at, Some(ram));
    if instant.elapsed() > Duration::from_millis(FRESH_MS)
        || clock().checked_sub(at).is_none_or(|age| age > FRESH_MS)
        || sensors.on_battery.is_none()
        || sensors.on_battery == Some(true) && sensors.battery_pct.is_none()
    {
        return Err(telemetry());
    }
    sensors.temperature_c = Some(f64::from(gpu.temperature_c));
    sensors.vram_total_bytes = Some(gpu.total_bytes);
    // NVML free includes memory reserved by the graphics driver.
    sensors.vram_used_bytes = Some(gpu.total_bytes - gpu.free_bytes);
    governor.set_sensors(sensors);
    preparation::verify_policy(governor, preparation::moment(started), Phase::Preflight)?;
    Ok(Sample { at, ram, gpu })
}

fn footprint(recipe: &Recipe, detected: &Value, model: &Model) -> ApiResult<Footprint> {
    let expert = &recipe.frame["expert"];
    let width = detected["width"].as_u64().ok_or_else(invalid)?;
    let rank = expert["rank"].as_u64().ok_or_else(invalid)?;
    let layers: BTreeSet<u64> = decode(expert["layers"].clone())?;
    let mode = expert["training_mode"].as_str().ok_or_else(invalid)?;
    let (tensors, _) = fusion_builder::expert_tensors(
        decode(expert["kind"].clone())?,
        &layers,
        width,
        rank,
        expert["intermediate"].as_u64().ok_or_else(invalid)?,
        mode,
    );
    // Only the production footprint estimator consumes this disposable local profile.
    let profile = registry::normalize(decode(json!({
        "key":"memory_probe","name":"Local memory probe","domain":"preflight",
        "kind":expert["kind"],"rank":rank,"alpha":expert["alpha"],"layers":layers,
        "tensors":tensors,"license":"Local preflight","runtimes":["cuda-nf4"],"quantization":"nf4",
        "dataset_sha256":Sha256Digest::from_bytes([0;32]),
        "base":{
            "revision":detected["source_revision"].as_str().unwrap_or("local"),
            "backbone_sha256":model.files_digest,"tokenizer_sha256":detected["tokenizer_sha256"],
            "architecture_sha256":detected["architecture_sha256"],"layers":detected["layers"],
            "width":width,"parameters":detected["parameters"],
        },
        "training":recipe.frame["training"],
    }))?)
    .map_err(bridge_error)?;
    let mask: Option<Vec<String>> = decode(recipe.frame["parameter_mask"].clone())?;
    training::estimate(
        &profile,
        Backend::Cuda,
        recipe.frame["max_length"].as_u64().ok_or_else(invalid)?,
        ModelLayout {
            text_parameters: detected["text_parameters"].as_u64(),
            vocab: detected["vocab"].as_u64(),
            intermediate: detected["intermediate"].as_u64(),
        },
        mask.as_deref(),
        0,
    )
    .map_err(bridge_error)
}

fn allowance(sample: Sample, policy: &Policy, footprint: &Footprint) -> ApiResult<u64> {
    let ram_reserve = (policy.min_free_ram_gib * GIB).ceil() as u64;
    let vram_reserve = (policy.min_free_vram_gib * GIB).ceil() as u64;
    if sample.ram.available_bytes.saturating_sub(ram_reserve) < footprint.ram {
        return Err(bridge_error(KvalahError::new(
            ErrorCode::Paused,
            format!(
                "Windows CUDA RAM available={} bytes, reserve={} bytes, required={} bytes",
                sample.ram.available_bytes, ram_reserve, footprint.ram
            ),
        )));
    }
    let limit = sample.gpu.free_bytes.saturating_sub(vram_reserve).min(
        policy
            .max_worker_mem_gib
            .map_or(u64::MAX, |v| (v * GIB) as u64),
    );
    if limit < footprint.vram || limit < 768 << 20 {
        return Err(bridge_error(KvalahError::new(
            ErrorCode::Paused,
            format!(
                "Windows CUDA free={} bytes, reserve={} bytes, budget={} bytes, required={} bytes",
                sample.gpu.free_bytes, vram_reserve, limit, footprint.vram
            ),
        )));
    }
    Ok(limit)
}

struct Observed {
    first: Sample,
    min_ram: u64,
    min_vram: u64,
    max_used: u64,
    max_temp: u32,
    max_utilization: u32,
    samples: u64,
}

impl Observed {
    fn new(x: Sample) -> Self {
        Self {
            first: x,
            min_ram: x.ram.available_bytes,
            min_vram: x.gpu.free_bytes,
            max_used: x.gpu.used_bytes,
            max_temp: x.gpu.temperature_c,
            max_utilization: x.gpu.utilization_pct,
            samples: 1,
        }
    }

    fn add(&mut self, x: Sample) {
        self.min_ram = self.min_ram.min(x.ram.available_bytes);
        self.min_vram = self.min_vram.min(x.gpu.free_bytes);
        self.max_used = self.max_used.max(x.gpu.used_bytes);
        self.max_temp = self.max_temp.max(x.gpu.temperature_c);
        self.max_utilization = self.max_utilization.max(x.gpu.utilization_pct);
        self.samples += 1;
    }
}

pub(super) async fn prepare(
    mut context: LocalContext,
    runtime: Runtime,
    model: Model,
    input: Input,
    stop: CancellationToken,
) -> ApiResult<Value> {
    let uuid = runtime.probe["cuda_device_uuid"]
        .as_str()
        .filter(|_| runtime.backend == "cuda" && runtime.checked_app_version == context.version)
        .ok_or_else(|| {
            domain(
                ErrorCode::RuntimeRequired,
                "Verify the Windows CUDA runtime and selected GPU",
            )
        })?
        .to_owned();
    if context.test || model.variant_id != "cuda-nf4" || !model.architecture_ok {
        return Err(domain(
            ErrorCode::ModelRequired,
            "Verify the compatible CUDA NF4 model",
        ));
    }
    let selected = model.clone();
    let (detected, recipe, estimated) = tokio::task::spawn_blocking(move || {
        let detected = fusion_builder::inspect(&selected)?;
        let recipe = Recipe::prepare(input, &detected, selected.total_bytes)?;
        let estimated = footprint(&recipe, &detected, &selected)?;
        Ok::<_, ApiError>((detected, recipe, estimated))
    })
    .await
    .map_err(|_| unavailable())??;
    context.sensors = host_sensors();
    let config = context.config(runtime.python.clone())?;
    let package = context.root.join("kvalah_compute");
    let policy = context.policy.clone();
    preparation::run_local(context, config, Workload::Training, true, stop, move |sidecar, governor, started, stop| {
        let device = NvidiaGpu::open(&uuid).map_err(|_| telemetry())?;
        let initial = current(&device, governor, started)?;
        allowance(initial, &policy, &estimated)?;
        super::mlx_preflight::trace(started, "native_runtime", json!({"state":"start",
            "ram_available_bytes":initial.ram.available_bytes,"vram_free_bytes":initial.gpu.free_bytes}));
        let probe = preparation::wait(
            sidecar, sidecar.begin("probe", json!({"backend":"cuda"})).map_err(preparation::python_error)?,
            stop, |_| Err(invalid()),
        )?;
        let verified = identity::checked_probe(&probe, runtime.python.to_str().ok_or_else(invalid)?, "cuda", &runtime.checked_app_version)
            .filter(|v| v["fingerprint"] == runtime.verification["fingerprint"])
            .filter(|_| probe["cuda_device_uuid"] == uuid
                && identity::hash_package(&package).is_ok_and(|hash| probe["package_sha256"] == hash))
            .ok_or_else(|| domain(ErrorCode::RuntimeMismatch, "CUDA runtime or physical GPU changed after verification"))?;
        let fresh = current(&device, governor, started)?;
        let limit = allowance(fresh, &policy, &estimated)?;
        super::mlx_preflight::trace(started, "native_runtime", json!({"state":"end",
            "ram_available_bytes":fresh.ram.available_bytes,"vram_free_bytes":fresh.gpu.free_bytes}));
        let mut frame = recipe.frame;
        frame["memory_limit_bytes"] = json!(limit);
        frame["cuda_device_uuid"] = json!(uuid);
        let binding = json!({
            "model_files_digest":model.files_digest,"architecture_sha256":detected["architecture_sha256"],
            "tokenizer_sha256":detected["tokenizer_sha256"],"runtime_fingerprint":verified["fingerprint"],
            "source_revision":detected["source_revision"],
            "backend":"cuda","variant_id":"cuda-nf4","quantization":"nf4-double-quant",
            "cuda_device_uuid":uuid,"precision":probe["precision"],"context":frame["max_length"],
            "expert":frame["expert"],"training":frame["training"],
            "parameter_mask":frame["parameter_mask"],"schema_sha256":recipe.tensors,
        });
        let request = sidecar.begin_memory_preflight(&model.model_dir, model.files_digest, "cuda", frame)
            .map_err(preparation::python_error)?;
        let mut observed: Vec<Observed> = Vec::new();
        let (mut result, gpu_ms) = poll_probe(sidecar, request, governor, started, stop,
            |governor, started| current(&device, governor, started),
            |sample, phase_start| {
                if phase_start {
                    observed.push(Observed::new(sample));
                } else {
                    observed.last_mut().ok_or_else(invalid)?.add(sample);
                }
                Ok(())
            },
        )?;
        if !matches!((binding["precision"].as_str(), result["compute_dtype"].as_str()),
            (Some("bf16"), Some("bfloat16")) | (Some("fp16"), Some("float16")))
        {
            return Err(domain(ErrorCode::RuntimeMismatch, "CUDA execution used a different compute dtype"));
        }
        let samples = result["samples"].as_array_mut().filter(|v| v.len() == 2 && observed.len() == 2).ok_or_else(invalid)?;
        for ((metrics, sample), residency) in samples.iter_mut().zip(observed).zip(["cold", "warm"]) {
            if metrics["residency"] != residency || metrics["peak_reserved_bytes"].as_u64().is_none_or(|n| n == 0 || n > limit) {
                return Err(invalid());
            }
            metrics["system_available_start_bytes"] = json!(sample.first.ram.available_bytes);
            metrics["system_available_min_bytes"] = json!(sample.min_ram);
            metrics["vram_free_min_bytes"] = json!(sample.min_vram);
            metrics["vram_used_peak_sampled_bytes"] = json!(sample.max_used);
            metrics["temperature_peak_sampled_c"] = json!(sample.max_temp);
            metrics["gpu_utilization_peak_sampled_pct"] = json!(sample.max_utilization);
            metrics["system_sample_count"] = json!(sample.samples);
        }
        let at = clock();
        result["ok"] = json!(true);
        result["source"] = json!("rust_desktop_local_fusion_preflight");
        result["profile"] = binding;
        result["profile_sha256"] = json!(datasets::digest_json(&result["profile"])?);
        result["governor_accounted_gpu_wall_ms"] = json!(gpu_ms);
        result["admission"] = json!({
            "budget_bytes":limit,"estimated_vram_bytes":estimated.vram,"estimated_ram_bytes":estimated.ram,
            "ram_available_bytes":fresh.ram.available_bytes,"total_ram_bytes":fresh.ram.total_bytes,
            "vram_free_bytes":fresh.gpu.free_bytes,"observed_at":fresh.at,
            "policy_revision":policy.revision,"gpu_target_pct":policy.gpu_target_pct,
        });
        result["recorded_at"] = json!(at);
        result["at"] = json!(at);
        result["backend"] = json!("cuda");
        result["max_length"] = result["context"].clone();
        result["files_digest"] = json!(model.files_digest);
        result["fingerprint"] = verified["fingerprint"].clone();
        Ok(result)
    }).await
}

pub(super) async fn run(
    app: &Arc<App>,
    prefs: Preferences,
    input: Value,
    stop: CancellationToken,
) -> ApiResult<Value> {
    let ctx = LocalContext::new(&app.compute, app, &prefs)?;
    let runtime = prefs.setup.runtime.ok_or_else(|| {
        domain(
            ErrorCode::RuntimeRequired,
            "Verify the Windows CUDA runtime",
        )
    })?;
    let model = prefs
        .setup
        .model
        .ok_or_else(|| domain(ErrorCode::ModelRequired, "Verify the local model"))?;
    let result = prepare(ctx, runtime, model, decode(input)?, stop.clone()).await?;
    if stop.is_cancelled() {
        return Err(domain(
            ErrorCode::Stopped,
            "Local CUDA memory preflight cancelled",
        ));
    }
    app.data
        .replace(RECORD, &serde_json::to_vec(&result).map_err(|_| invalid())?)
        .map_err(bridge_error)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_subtracts_both_reserves_and_respects_worker_limit() {
        let sample = Sample {
            at: 1,
            ram: Memory {
                total_bytes: 16 << 30,
                available_bytes: 8 << 30,
                low: false,
            },
            gpu: GpuSample {
                total_bytes: 8 << 30,
                used_bytes: 1 << 30,
                free_bytes: 6 << 30,
                utilization_pct: 0,
                temperature_c: 40,
            },
        };
        let policy = Policy::default();
        let mut needs = Footprint {
            backbone: 0,
            weights: 0,
            gradients: 0,
            optimizer: 0,
            activations: 0,
            temporary: 0,
            ram: 3 << 30,
            vram: 4 << 30,
            unified_memory: None,
        };
        assert!(allowance(sample, &policy, &needs).is_ok_and(|n| n == 9 << 29));
        let capped = Policy {
            max_worker_mem_gib: Some(3.0),
            ..policy.clone()
        };
        assert!(allowance(sample, &capped, &needs).is_err());
        needs.vram = 5 << 30;
        assert!(allowance(sample, &policy, &needs).is_err());
        needs.vram = 4 << 30;
        needs.ram = 7 << 30;
        assert!(allowance(sample, &policy, &needs).is_err());
    }
}
