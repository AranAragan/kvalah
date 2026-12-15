use super::{participation::domain, preparation, *};
use kvalah_core::ErrorCode;
use kvalah_fusion::registry::{ExpertKind, LocalOptimizer};
use kvalah_governor::{Governor, Phase, Sensors};
use kvalah_platform::{UnifiedMemory, UnifiedPressure};
use kvalah_python::{Request as PythonRequest, Supervisor, identity};
use kvalah_scheduler::{MemoryPressure, Workload};
use std::{collections::BTreeSet, time::Instant};

const RECORD: &str = "compute-local-mlx-preflight.json";
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
pub(super) const FRESH_MS: u64 = 2_000;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy)]
pub(super) struct Memory {
    value: UnifiedMemory,
    at: u64,
}

impl Memory {
    pub fn sample() -> ApiResult<Self> {
        let at = clock();
        let value = kvalah_platform::unified_memory().map_err(|_| {
            domain(
                ErrorCode::MemoryTelemetry,
                "Current Apple Silicon Unified Memory sensors are unavailable",
            )
        })?;
        Ok(Self { value, at })
    }

    pub fn install(self, sensors: &mut Sensors) {
        sensors.ram_available_bytes = Some(self.value.available_bytes);
        sensors.ram_observed_at = Some(self.at);
        sensors.memory_pressure = Some(match self.value.pressure {
            UnifiedPressure::Normal => MemoryPressure::Normal,
            UnifiedPressure::Warning => MemoryPressure::Warning,
            UnifiedPressure::Critical => MemoryPressure::Critical,
        });
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(super) fn for_stage(self, policy: &Policy, initial: bool) -> ApiResult<Sensors> {
        let mut sensors = super::host::activity();
        self.require_normal(clock(), reserve(policy))?;
        if initial {
            self.budget(clock(), policy, 3 * GIB)?;
        }
        self.install(&mut sensors);
        Ok(sensors)
    }

    fn require_normal(self, now: u64, reserve: u64) -> ApiResult<()> {
        if now.checked_sub(self.at).is_none_or(|age| age > FRESH_MS) {
            return Err(domain(
                ErrorCode::MemoryTelemetry,
                "Unified Memory sample is stale",
            ));
        }
        if self.value.pressure != UnifiedPressure::Normal {
            return Err(bridge_error(KvalahError::new(
                ErrorCode::Paused,
                format!(
                    "Unified Memory pressure {:?}, available {} bytes",
                    self.value.pressure, self.value.available_bytes
                ),
            )));
        }
        if self.value.available_bytes < reserve {
            return Err(insufficient(self, reserve, 0, 0));
        }
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(super) fn suffix_budget(
        self,
        policy: &Policy,
        required: u64,
    ) -> ApiResult<(u64, u64, u64, u64)> {
        let b = self.budget(clock(), policy, required)?;
        Ok((
            self.value.total_bytes,
            self.value.available_bytes,
            b.limit,
            b.reserve,
        ))
    }

    fn budget(self, now: u64, policy: &Policy, required: u64) -> ApiResult<Budget> {
        let reserve = reserve(policy);
        self.require_normal(now, 0)?;
        let limit = self
            .value
            .available_bytes
            .saturating_sub(reserve)
            .min(self.value.total_bytes * 3 / 5)
            .min(
                policy
                    .max_worker_mem_gib
                    .map_or(u64::MAX, |n| (n * GIB as f64) as u64),
            );
        if limit < required {
            return Err(insufficient(self, reserve, limit, required));
        }
        Ok(Budget {
            limit,
            reserve,
            required,
        })
    }
}

fn reserve(policy: &Policy) -> u64 {
    ((policy.min_free_ram_gib * GIB as f64).ceil() as u64).max(768 * MIB)
}

fn insufficient(memory: Memory, reserve: u64, limit: u64, required: u64) -> ApiError {
    bridge_error(KvalahError::new(
        ErrorCode::InsufficientUnifiedMemory,
        format!(
            "Unified Memory available={} bytes, reserve={} bytes, budget={} bytes, required={} bytes",
            memory.value.available_bytes, reserve, limit, required
        ),
    ))
}

struct Budget {
    limit: u64,
    reserve: u64,
    required: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeTraining {
    optimizer: LocalOptimizer,
    lr: f64,
    local_steps: u64,
    grad_accum: u64,
    clip: f64,
}

impl Default for ProbeTraining {
    fn default() -> Self {
        Self {
            optimizer: LocalOptimizer::Adamw,
            lr: 0.001,
            local_steps: 4,
            grad_accum: 1,
            clip: 1.0,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    kind: Option<ExpertKind>,
    max_length: Option<u64>,
    layers: Option<Vec<u64>>,
    rank: Option<u64>,
    alpha: Option<f64>,
    intermediate: Option<u64>,
    training_mode: Option<String>,
    parameter_mask: Option<Vec<String>>,
    #[serde(default)]
    training: ProbeTraining,
}

pub(super) struct Recipe {
    pub frame: Value,
    pub tensors: Sha256Digest,
    required: u64,
}

impl Recipe {
    pub fn prepare(input: Input, model: &Value, bytes: u64) -> ApiResult<Self> {
        let kind = input.kind.unwrap_or(ExpertKind::FfaLora);
        let width = model["width"].as_u64().ok_or_else(invalid)?;
        let model_layers = model["layers"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(invalid)?;
        let layers = input.layers.unwrap_or_else(|| vec![model_layers - 1]);
        let selected: BTreeSet<_> = layers.iter().copied().collect();
        let context = input.max_length.unwrap_or(64);
        let rank = input.rank.unwrap_or(4);
        let alpha = input.alpha.unwrap_or(2. * rank as f64);
        let intermediate = input.intermediate.unwrap_or(256);
        let mode = input.training_mode.as_deref().unwrap_or("full");
        let training = input.training;
        if !matches!(context, 64 | 128 | 256 | 512 | 1024)
            || context > model["context"].as_u64().ok_or_else(invalid)?
            || !(1..=8).contains(&selected.len())
            || selected.len() != layers.len()
            || selected.iter().any(|layer| *layer >= model_layers)
            || !(1..=width.min(512)).contains(&rank)
            || !(alpha > 0.0 && alpha <= 1024.0)
            || !(1..=32768).contains(&intermediate)
            || !matches!(mode, "full" | "down")
            || !(1..=8).contains(&training.local_steps)
            || !(1..=4).contains(&training.grad_accum)
            || !(training.lr > 0.0
                && training.lr <= 1.0
                && training.clip > 0.0
                && training.clip <= 100.0)
        {
            return Err(invalid());
        }
        let (tensors, elements) =
            fusion_builder::expert_tensors(kind, &selected, width, rank, intermediate, mode);
        let weights = elements * 4;
        if weights > 128 * MIB {
            return Err(domain(
                ErrorCode::InsufficientUnifiedMemory,
                "Expert exceeds the disposable probe's 128 MiB weight cap",
            ));
        }
        let mask = input
            .parameter_mask
            .map(|mask| {
                let keys: BTreeSet<_> = mask.iter().cloned().collect();
                if keys.is_empty()
                    || keys.len() != mask.len()
                    || keys.iter().any(|key| {
                        !tensors.iter().any(|row| {
                            row["name"].as_str() == Some(key) && row["trainable"] == true
                        })
                    })
                {
                    return Err(invalid());
                }
                Ok(keys)
            })
            .transpose()?;
        let span = model_layers - selected.first().ok_or_else(invalid)?;
        let base_ffn = model["intermediate"].as_u64().ok_or_else(invalid)?;
        // Model files, FP32 parameters/gradients/moments and a conservative
        // activation and scratch allowance. This is admission, never a measured peak.
        let activations = context * span * (4 * width + 3 * base_ffn) * 4;
        let required = bytes
            .checked_add(weights * 5 + activations.max(512 * MIB))
            .ok_or_else(invalid)?
            .max(768 * MIB);
        Ok(Self {
            tensors: datasets::digest_json(&json!(tensors))?,
            required,
            frame: json!({"max_length":context,"training":training,"parameter_mask":mask,
                "expert":{"kind":kind,"key":"memory_probe","layers":selected,"rank":rank,"alpha":alpha,
                    "intermediate":intermediate,"training_mode":mode}}),
        })
    }
}

#[derive(Clone, Copy)]
struct Observe {
    begin: Memory,
    lowest_available: u64,
    count: u64,
}

impl Observe {
    fn push(&mut self, sample: Memory) {
        self.lowest_available = self.lowest_available.min(sample.value.available_bytes);
        self.count += 1;
    }
}

fn current(governor: &mut Governor, started: Instant, reserve: u64) -> ApiResult<Memory> {
    let sample = Memory::sample()?;
    sample.require_normal(clock(), reserve)?;
    let mut sensors = super::host::activity();
    sample.install(&mut sensors);
    governor.set_sensors(sensors);
    preparation::verify_policy(governor, preparation::moment(started), Phase::Preflight)?;
    Ok(sample)
}

fn sidecar_error(error: kvalah_python::Error) -> ApiError {
    bridge_error(KvalahError::new(
        error.code().parse().unwrap_or(ErrorCode::Unavailable),
        format!("Python Sidecar: {}", error.code()),
    ))
}

fn stopped() -> ApiError {
    domain(
        ErrorCode::Stopped,
        "Local Fusion memory preflight cancelled or timed out",
    )
}

pub(super) fn trace(started: Instant, event: &str, details: Value) {
    if std::env::var_os("KVALAH_LAB_PROFILE_PHASES").as_deref() == Some(std::ffi::OsStr::new("1")) {
        eprintln!(
            "KVALAH_NATIVE_PREFLIGHT {}",
            json!({
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "event":event,
                "details":details
            })
        );
    }
}

pub(super) fn poll_probe<T>(
    sidecar: &Supervisor,
    mut request: PythonRequest,
    governor: &mut Governor,
    started: Instant,
    stop: &CancellationToken,
    mut sample: impl FnMut(&mut Governor, Instant) -> ApiResult<T>,
    mut observe: impl FnMut(T, bool) -> ApiResult<()>,
) -> ApiResult<(Value, u64)> {
    const DEADLINE_MS: u64 = 180_000;
    let mut phases = 0;
    let max_wall_ms = (governor.policy().daily_hours * 3_600_000.0) as u64;
    let mut update_at = Instant::now();
    let mut next_permit_at = update_at;
    let mut granted_at: Option<u64> = None;
    let mut waiting = None;
    let initial_wall = governor.ledger().wall_ms;
    let mut charged_ms = 0_u64;
    let mut diagnostic_frames = 0;
    let mut policy_wait_ms = 0_u64;
    let mut wait_started = None;
    trace(
        started,
        "measurement_started",
        json!({"deadline_ms":DEADLINE_MS,"gpu_target_pct":governor.policy().gpu_target_pct,
            "preparation_ms":started.elapsed().as_millis()}),
    );
    let mut loop_run = || {
        loop {
            let now = Instant::now();
            let when = preparation::moment(started);
            if stop.is_cancelled() {
                return Err(stopped());
            }
            if when.monotonic_ms >= DEADLINE_MS {
                return Err(preflight_time_budget(when.monotonic_ms, 0, DEADLINE_MS));
            }
            if initial_wall.saturating_add(when.monotonic_ms) >= max_wall_ms {
                return Err(domain(ErrorCode::Paused, "Governor: DailyBudget"));
            }
            if now >= update_at {
                let live = sample(governor, started)?;
                if phases > 0 {
                    observe(live, false)?;
                }
                update_at = now + SAMPLE_INTERVAL;
            }
            for event in sidecar
                .take_events()
                .into_iter()
                .filter(|event| event["id"] == request.id)
            {
                match event["type"].as_str() {
                    Some("memory_phase") => {
                        if ["cold", "warm"].get(phases).copied() != event["residency"].as_str() {
                            return Err(invalid());
                        }
                        observe(sample(governor, started)?, true)?;
                        phases += 1;
                        trace(started, "residency", json!({"name":event["residency"]}));
                    }
                    Some("preflight_diagnostic") if diagnostic_frames < 96 => {
                        diagnostic_frames += 1;
                        // The Sidecar frame belongs to this request. Only the
                        // fixed numeric and categorical fields enter the log.
                        if let (Some(stage), Some(state), Some(ms)) = (
                            event["stage"].as_str(),
                            event["state"].as_str(),
                            event["mono_ms"].as_u64(),
                        ) && stage.len() <= 40
                            && stage.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
                            && matches!(state, "start" | "end" | "error")
                        {
                            trace(
                                started,
                                "sidecar_stage",
                                json!({
                                    "stage":stage,"state":state,"mono_ms":ms,
                                    "duration_ms":event["duration_ms"].as_u64(),
                                    "allocated_bytes":event["allocated_bytes"].as_u64(),
                                    "reserved_bytes":event["reserved_bytes"].as_u64()
                                }),
                            );
                        }
                    }
                    Some("permit_request") => {
                        if waiting.is_some() || phases == 0 {
                            return Err(invalid());
                        }
                        waiting = event["step"].as_u64();
                        if let Some(since) = granted_at.take() {
                            let active_ms = when.monotonic_ms.saturating_sub(since);
                            charged_ms = charged_ms.saturating_add(active_ms);
                            let delay_ms = governor
                                .after_step(active_ms, since, when)
                                .map_err(bridge_error)?;
                            let delay_ms = delay_ms.ceil() as u64;
                            next_permit_at = now + Duration::from_millis(delay_ms.min(DEADLINE_MS));
                            wait_started = Some(when.monotonic_ms);
                            trace(
                                started,
                                "governor_wait",
                                json!({
                                    "step":waiting,"active_ms":active_ms,"delay_ms":delay_ms
                                }),
                            );
                            fits_next_permit(when.monotonic_ms, delay_ms, DEADLINE_MS)?;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(step) = waiting.filter(|_| now >= next_permit_at) {
                observe(sample(governor, started)?, false)?;
                if stop.is_cancelled() {
                    return Err(stopped());
                }
                request.permit_step(step).map_err(sidecar_error)?;
                trace(started, "permit_granted", json!({"step":step}));
                let now_ms = preparation::moment(started).monotonic_ms;
                if let Some(since) = wait_started.take() {
                    policy_wait_ms += now_ms.saturating_sub(since);
                }
                granted_at = Some(now_ms);
                waiting = None;
            }
            if let Some(result) = request.try_reply() {
                let result = result.map_err(sidecar_error)?;
                if phases != 2 {
                    return Err(invalid());
                }
                observe(sample(governor, started)?, false)?;
                return Ok(result);
            }
            std::thread::sleep(Duration::from_millis(12));
        }
    };
    let outcome = loop_run();
    let at = preparation::moment(started);
    if let Some(since) = granted_at {
        charged_ms = charged_ms.saturating_add(at.monotonic_ms.saturating_sub(since));
    }
    if let Some(since) = wait_started {
        policy_wait_ms += at.monotonic_ms.saturating_sub(since);
    }
    trace(
        started,
        "measurement_finished",
        json!({
            "ok":outcome.is_ok(),"cancelled":stop.is_cancelled(),
            "residencies_started":phases,
            "active_gpu_ms":charged_ms,"policy_wait_ms":policy_wait_ms,
            "error":outcome.as_ref().err().and_then(|error| error.code)
        }),
    );
    if outcome.is_err() {
        request.cancel();
    }
    governor.account(at, 0, charged_ms, 0, 0, None);
    Ok((outcome?, charged_ms))
}

fn preflight_time_budget(elapsed_ms: u64, wait_ms: u64, deadline_ms: u64) -> ApiError {
    ApiError {
        diagnostics: Some(json!({
            "stage":"training_memory_preflight","budget":"wall_time",
            "elapsed_ms":elapsed_ms,"next_permit_wait_ms":wait_ms,"deadline_ms":deadline_ms
        })),
        ..domain(
            ErrorCode::PreflightFailed,
            "The next governed step exceeds the memory preflight deadline",
        )
    }
}

fn fits_next_permit(elapsed_ms: u64, delay_ms: u64, deadline_ms: u64) -> ApiResult<()> {
    if elapsed_ms.saturating_add(delay_ms) >= deadline_ms {
        return Err(preflight_time_budget(elapsed_ms, delay_ms, deadline_ms));
    }
    Ok(())
}

#[test]
fn warm_permit_keeps_the_original_deadline_at_low_duty() {
    assert!(fits_next_permit(179_600, 333, 180_000).is_ok());
    let refusal = fits_next_permit(179_954, 333, 180_000).unwrap_err();
    assert_eq!(refusal.code, Some("PREFLIGHT_FAILED"));
    assert_eq!(refusal.diagnostics.unwrap()["next_permit_wait_ms"], 333);
    assert!(fits_next_permit(180_000, 0, 180_000).is_err());
}
fn measure(
    sidecar: &Supervisor,
    request: PythonRequest,
    governor: &mut Governor,
    started: Instant,
    stop: &CancellationToken,
    budget: &Budget,
) -> ApiResult<Value> {
    let mut samples: Vec<Observe> = Vec::new();
    let (mut result, charged_ms) = poll_probe(
        sidecar,
        request,
        governor,
        started,
        stop,
        |governor, started| current(governor, started, budget.reserve),
        |live, phase_start| {
            if phase_start {
                samples.push(Observe {
                    begin: live,
                    lowest_available: live.value.available_bytes,
                    count: 1,
                });
            } else {
                samples.last_mut().ok_or_else(invalid)?.push(live);
            }
            Ok(())
        },
    )?;
    let measured = result["samples"]
        .as_array_mut()
        .filter(|rows| rows.len() == 2 && samples.len() == 2)
        .ok_or_else(invalid)?;
    for ((row, observed), residency) in measured.iter_mut().zip(samples).zip(["cold", "warm"]) {
        let peak = row["mlx_peak_bytes"]
            .as_u64()
            .filter(|n| (1..=budget.limit).contains(n));
        let extra = row["additional_peak_bytes"].as_u64();
        if peak.is_none()
            || extra.is_none()
            || row["residency"] != residency
            || row["peak_footprint_bytes"].as_u64().is_none_or(|n| n == 0)
        {
            return Err(invalid());
        }
        row["pressure"] = json!("normal");
        row["system_available_start_bytes"] = json!(observed.begin.value.available_bytes);
        row["system_available_min_bytes"] = json!(observed.lowest_available);
        row["system_sample_count"] = json!(observed.count);
        row["additional_peak_bytes"] = json!(
            extra.unwrap_or_default().max(
                observed
                    .begin
                    .value
                    .available_bytes
                    .saturating_sub(observed.lowest_available)
            )
        );
    }
    result["governor_accounted_gpu_wall_ms"] = json!(charged_ms);
    Ok(result)
}

pub(super) async fn run(
    app: &Arc<App>,
    prefs: Preferences,
    input: Value,
    stop: CancellationToken,
) -> ApiResult<Value> {
    let ctx = preparation::LocalContext::new(&app.compute, app, &prefs)?;
    let runtime = prefs.setup.runtime.as_ref().filter(|r| {
        r.backend == "mlx" && r.probe["backend_ok"] == true && r.checked_app_version == ctx.version
    });
    let Some(runtime) = runtime.cloned().filter(|_| {
        cfg!(all(target_os = "macos", target_arch = "aarch64"))
            && prefs.setup.profile_id == preparation::OFFICIAL_PROFILE
    }) else {
        return Err(domain(
            ErrorCode::RuntimeRequired,
            "Verify the Native MLX runtime on an Apple Silicon Mac",
        ));
    };
    let model = prefs
        .setup
        .model
        .filter(|m| m.variant_id == "mlx-4bit" && m.architecture_ok)
        .ok_or_else(|| domain(ErrorCode::ModelRequired, "Verify the local MLX model"))?;
    let input: Input = decode(input)?;
    let selected = model.clone();
    let (detected, recipe) = tokio::task::spawn_blocking(move || {
        let detected = fusion_builder::inspect(&selected)?;
        let recipe = Recipe::prepare(input, &detected, selected.total_bytes)?;
        Ok::<_, ApiError>((detected, recipe))
    })
    .await
    .map_err(|_| unavailable())??;
    let admission_policy = ctx.policy.clone();
    let required = recipe.required;
    let ctx = ctx.with_sampler("apple_mlx_training", move || {
        let mut sensors = super::host::activity();
        let initial = Memory::sample()?;
        initial.budget(clock(), &admission_policy, required)?;
        initial.install(&mut sensors);
        Ok(sensors)
    });
    let config = ctx.config(runtime.python.clone())?;
    let package = ctx.root.join("kvalah_compute");
    let policy = ctx.policy.clone();
    let profile_path = ctx.path.clone();
    let result = preparation::run_local(ctx, config, Workload::Training, true, stop.clone(), move |sidecar, governor, started, stop| {
        let probe = preparation::wait(sidecar, sidecar.begin("probe", json!({"backend":"mlx"})).map_err(sidecar_error)?, stop, |_| Err(invalid()))?;
        let verified = identity::checked_probe(&probe, runtime.python.to_str().ok_or_else(invalid)?, "mlx", &runtime.checked_app_version)
            .filter(|v| v["fingerprint"] == runtime.verification["fingerprint"])
            .filter(|_| identity::hash_package(&package).is_ok_and(|hash| probe["package_sha256"] == hash))
            .ok_or_else(|| domain(ErrorCode::RuntimeMismatch, "Native MLX runtime identity changed after verification"))?;
        let fresh = current(governor, started, reserve(&policy))?;
        let budget = fresh.budget(clock(), &policy, recipe.required)?;
        let mut frame = recipe.frame;
        frame["memory_limit_bytes"] = json!(budget.limit);
        let binding = json!({"model_files_digest":model.files_digest,"architecture_sha256":detected["architecture_sha256"],
            "tokenizer_sha256":detected["tokenizer_sha256"],"runtime_fingerprint":verified["fingerprint"],
            "backend":"mlx","variant_id":"mlx-4bit","quantization":{"bits":4,"group_size":64,"mode":"affine"},
            "context":frame["max_length"],"expert":frame["expert"],"training":frame["training"],
            "parameter_mask":frame["parameter_mask"],"schema_sha256":recipe.tensors});
        let request = sidecar.begin_memory_preflight(&model.model_dir, model.files_digest, "mlx", frame).map_err(sidecar_error)?;
        let mut result = measure(sidecar, request, governor, started, stop, &budget)?;
        result["ok"] = json!(true);
        result["source"] = json!("rust_desktop_local_fusion_preflight");
        result["profile"] = binding;
        result["profile_sha256"] = json!(datasets::digest_json(&result["profile"])?);
        result["recorded_at"] = json!(clock());
        result["admission"] = json!({"budget_bytes":budget.limit,"reserve_bytes":budget.reserve,"required_bytes":budget.required,
            "available_bytes":fresh.value.available_bytes,"free_bytes":fresh.value.free_bytes,"total_bytes":fresh.value.total_bytes,
            "memory_pressure":"normal","observed_at":fresh.at,"policy_revision":policy.revision,"gpu_target_pct":policy.gpu_target_pct});
        Ok(result)
    }).await?;
    if stop.is_cancelled() {
        return Err(stopped());
    }
    Directory::open(&profile_path)
        .map_err(bridge_error)?
        .replace(RECORD, &serde_json::to_vec(&result).map_err(|_| invalid())?)
        .map_err(bridge_error)?;
    Ok(result)
}

pub(super) fn record(app: &App, setup: &preparation::Setup) -> ApiResult<Vec<Value>> {
    let key = if setup.runtime.as_ref().is_some_and(|r| r.backend == "cuda") {
        "compute-local-cuda-preflight.json"
    } else {
        RECORD
    };
    let Some(bytes) = app.data.read(key, 64 << 10).map_err(bridge_error)? else {
        return Ok(Vec::new());
    };
    let result: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let matches = setup
        .runtime
        .as_ref()
        .zip(setup.model.as_ref())
        .is_some_and(|(runtime, model)| {
            result["profile"]["model_files_digest"] == json!(model.files_digest)
                && result["profile"]["runtime_fingerprint"] == runtime.verification["fingerprint"]
                && (runtime.backend != "cuda"
                    || runtime.probe["cuda_device_uuid"].is_string()
                        && result["profile"]["cuda_device_uuid"]
                            == runtime.probe["cuda_device_uuid"])
        });
    Ok(if matches { vec![result] } else { Vec::new() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_uses_fresh_normal_memory_and_preserves_policy_reserve() {
        let sample = Memory {
            value: UnifiedMemory {
                total_bytes: 16 * GIB,
                free_bytes: 4 * GIB,
                available_bytes: 8 * GIB,
                pressure: UnifiedPressure::Normal,
            },
            at: 8_000,
        };
        let policy = Policy {
            max_worker_mem_gib: Some(5.0),
            ..Policy::default()
        };
        let granted = sample.budget(8_001, &policy, 4 * GIB).unwrap();
        assert_eq!((granted.limit, granted.reserve), (5 * GIB, 2 * GIB));
        assert_eq!(
            sample.budget(8_001, &policy, 7 * GIB).err().unwrap().code,
            Some("BLOCKED_INSUFFICIENT_UNIFIED_MEMORY")
        );
        assert_eq!(
            sample.budget(10_001, &policy, 4 * GIB).err().unwrap().code,
            Some("MEMORY_TELEMETRY")
        );
        for pressure in [UnifiedPressure::Warning, UnifiedPressure::Critical] {
            let unsafe_sample = Memory {
                value: UnifiedMemory {
                    pressure,
                    ..sample.value
                },
                ..sample
            };
            assert_eq!(
                unsafe_sample
                    .budget(8_001, &policy, 4 * GIB)
                    .err()
                    .unwrap()
                    .code,
                Some("PAUSED")
            );
        }
    }

    #[test]
    fn local_recipe_binds_layers_optimizer_and_trainable_mask() {
        let model = json!({"layers":26,"width":3072,"context":256,"intermediate":8192});
        let historical = json!({"max_length":256,"rank":8,"layers":[12,13,14,15]});
        let recipe = Recipe::prepare(decode(historical.clone()).unwrap(), &model, 3 * GIB).unwrap();
        assert_eq!(recipe.frame["expert"]["layers"], json!([12, 13, 14, 15]));
        assert_eq!(recipe.frame["expert"]["alpha"], 16.0);
        assert_eq!(recipe.frame["training"]["local_steps"], 4);
        for (key, value) in [
            ("layers", json!([12, 12])),
            ("layers", json!([26])),
            ("max_length", json!(512)),
            ("parameter_mask", json!(["layers.12.fusion.A"])),
        ] {
            let mut rejected = historical.clone();
            rejected[key] = value;
            assert!(Recipe::prepare(decode(rejected).unwrap(), &model, 3 * GIB).is_err());
        }
    }
}
