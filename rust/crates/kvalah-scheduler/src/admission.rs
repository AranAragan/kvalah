use kvalah_core::{RuntimeFingerprint, Sha256Digest};
use kvalah_protocol::dto::Backend;
use serde::{Deserialize, Serialize};

pub const MAX_SAMPLE_AGE_MS: u64 = 20_000;
pub const HEARTBEAT_LIMIT_MS: u64 = 30_000;

#[derive(Clone, Copy, Debug, Ord, PartialOrd, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Workload {
    Training,
    Evaluation,
    /// Established wire name for local inference.
    #[serde(alias = "local_inference")]
    Inference,
    DistributedInference,
    #[serde(alias = "hybrid_inference")]
    Hybrid,
    AgentTask,
    Offload,
    ModelLoading,
    /// CPU-side verification and runtime interrogation without model placement.
    RuntimeProbe,
    ModelTransfer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressure {
    Normal,
    Warning,
    Critical,
    Unknown,
}

/// Only an administrator-approved, verified calibration belongs here.
/// A Worker-supplied reference is compared to this authority-owned record.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Calibration {
    pub profile_key: Sha256Digest,
    pub runtime: RuntimeFingerprint,
    pub valid_until: u64,
    pub required_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Requirement {
    pub workload: Workload,
    pub backend: Backend,
    pub runtime: Option<RuntimeFingerprint>,
    pub model: Option<Sha256Digest>,
    pub context: u16,
    pub ram_bytes: u64,
    pub vram_bytes: u64,
    pub disk_bytes: u64,
    pub traffic_bytes: u64,
    pub calibration: Option<Calibration>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    pub approved: bool,
    pub drained: bool,
    pub consent: bool,
    pub allowed_workloads: Vec<Workload>,
    pub heartbeat_at: Option<u64>,
    pub transport_age_ms: Option<u64>,
    pub backend: Option<Backend>,
    pub runtime: Option<RuntimeFingerprint>,
    pub runtime_observed_at: Option<u64>,
    pub model: Option<Sha256Digest>,
    pub calibration_key: Option<Sha256Digest>,
    pub preflight_ok: bool,
    pub preflight_context: Option<u16>,
    pub ram_sample_age_ms: Option<u64>,
    pub gpu_sample_age_ms: Option<u64>,
    pub ram_available: Option<u64>,
    pub ram_reserve: Option<u64>,
    pub vram_free: Option<u64>,
    pub vram_reserve: Option<u64>,
    pub worker_limit: Option<u64>,
    pub memory_pressure: MemoryPressure,
    pub temperature_c: Option<f64>,
    pub temperature_limit_c: Option<f64>,
    pub disk_available: Option<u64>,
    pub traffic_remaining: Option<u64>,
    pub cpu_budget_pct: Option<u8>,
    pub gpu_duty_pct: Option<u8>,
    pub governor_allowed: bool,
    pub busy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Admission {
    DeviceNotApproved,
    DeviceDrained,
    DeviceOffline,
    HeartbeatExpired,
    FusionDisabled,
    ForbiddenScope,
    BackendIncompatible,
    RuntimeMismatch,
    ModelDigestMismatch,
    PreflightRequired,
    ContextUnsupported,
    DeviceBusy,
    TelemetryStale,
    TemperatureUnavailable,
    ThermalLimit,
    InvalidCalibration,
    InsufficientVram,
    MemoryTelemetry,
    BlockedInsufficientUnifiedMemory,
    InsufficientRam,
    InsufficientDisk,
    TrafficCap,
    ResourcePolicyBlocked,
}

fn recent(now: u64, sample: Option<u64>, limit: u64) -> bool {
    sample
        .and_then(|t| now.checked_sub(t))
        .is_some_and(|age| age <= limit)
}

fn sample_is_fresh(heartbeat: u64, transport: Option<u64>, sample: Option<u64>) -> bool {
    match (transport, sample) {
        (Some(transport), Some(sample)) => {
            heartbeat.saturating_add(transport).saturating_add(sample) <= MAX_SAMPLE_AGE_MS
        }
        _ => false,
    }
}

pub fn admit(
    task: &Requirement,
    device: &DeviceSnapshot,
    now: u64,
) -> std::result::Result<(), Admission> {
    use Admission::*;
    if !device.approved {
        return Err(DeviceNotApproved);
    }
    if device.drained {
        return Err(DeviceDrained);
    }
    let seen = device.heartbeat_at.ok_or(DeviceOffline)?;
    let elapsed = now
        .checked_sub(seen)
        .filter(|d| *d < HEARTBEAT_LIMIT_MS)
        .ok_or(HeartbeatExpired)?;
    if !device.consent {
        return Err(match task.workload {
            Workload::Training => FusionDisabled,
            _ => ForbiddenScope,
        });
    }
    if !device.allowed_workloads.contains(&task.workload) {
        return Err(ForbiddenScope);
    }
    if task.backend == Backend::NativeCpu && task.workload != Workload::Offload {
        return Err(BackendIncompatible);
    }
    if device.backend.as_ref() != Some(&task.backend) {
        return Err(BackendIncompatible);
    }
    if let Some(expected) = task.runtime
        && (device.runtime != Some(expected)
            || !recent(now, device.runtime_observed_at, HEARTBEAT_LIMIT_MS))
    {
        return Err(RuntimeMismatch);
    }
    if task.model.is_some() && device.model != task.model {
        return Err(ModelDigestMismatch);
    }
    if !device.preflight_ok {
        return Err(PreflightRequired);
    }
    let cuda = task.backend == Backend::Cuda;
    let mlx = task.backend == Backend::Mlx;
    if (cuda || mlx) && device.preflight_context.unwrap_or(0) < task.context {
        return Err(ContextUnsupported);
    }
    if device.busy {
        return Err(DeviceBusy);
    }
    let fresh = |sample| sample_is_fresh(elapsed, device.transport_age_ms, sample);
    if !fresh(device.ram_sample_age_ms) || cuda && !fresh(device.gpu_sample_age_ms) {
        return Err(TelemetryStale);
    }
    if cuda
        && (!device.temperature_c.is_some_and(f64::is_finite)
            || !device.temperature_limit_c.is_some_and(f64::is_finite))
    {
        return Err(TemperatureUnavailable);
    }
    if device
        .temperature_c
        .zip(device.temperature_limit_c)
        .is_some_and(|(temp, limit)| temp >= limit)
    {
        return Err(ThermalLimit);
    }
    let calibrated = if let Some(calibration) = &task.calibration {
        if device.calibration_key != Some(calibration.profile_key)
            || device.runtime != Some(calibration.runtime)
            || now >= calibration.valid_until
        {
            return Err(InvalidCalibration);
        }
        calibration.required_bytes
    } else {
        0
    };
    if cuda {
        let free = device
            .vram_free
            .zip(device.vram_reserve)
            .ok_or(TelemetryStale)?;
        if free.0 < task.vram_bytes.max(calibrated).saturating_add(free.1) {
            return Err(InsufficientVram);
        }
    }
    if mlx {
        match device.memory_pressure {
            MemoryPressure::Normal => (),
            MemoryPressure::Unknown => return Err(MemoryTelemetry),
            _ => return Err(BlockedInsufficientUnifiedMemory),
        }
    }
    let ram = device.ram_available.zip(device.ram_reserve).ok_or(if mlx {
        MemoryTelemetry
    } else {
        InsufficientRam
    })?;
    let work_ram = if mlx {
        task.ram_bytes.max(calibrated)
    } else {
        task.ram_bytes
    };
    if ram.0 < work_ram.saturating_add(ram.1) {
        return Err(if mlx {
            BlockedInsufficientUnifiedMemory
        } else {
            InsufficientRam
        });
    }
    if device
        .disk_available
        .is_none_or(|bytes| bytes < task.disk_bytes)
    {
        return Err(InsufficientDisk);
    }
    if device
        .traffic_remaining
        .is_none_or(|bytes| bytes < task.traffic_bytes)
    {
        return Err(TrafficCap);
    }
    let allowed_pct = |v| matches!(v, Some(1..=100));
    if !device.governor_allowed
        || !allowed_pct(device.cpu_budget_pct)
        || (cuda || mlx) && !allowed_pct(device.gpu_duty_pct)
        || device.worker_limit.is_some_and(|limit| {
            (if cuda {
                task.vram_bytes.max(calibrated)
            } else {
                work_ram
            }) > limit
        })
    {
        return Err(ResourcePolicyBlocked);
    }
    Ok(())
}
