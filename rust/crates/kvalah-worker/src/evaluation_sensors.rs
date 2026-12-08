use kvalah_core::{ErrorCode, KvalahError, Result};
use kvalah_fusion::evaluation::Requirements;
use kvalah_governor::{Policy, Sensors};
use kvalah_platform::UnifiedPressure;
use kvalah_protocol::dto::Backend;
use kvalah_scheduler::MemoryPressure;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;
const MAX_SAMPLE_TIME: Duration = Duration::from_secs(2);

fn unavailable() -> KvalahError {
    KvalahError::new(
        ErrorCode::MemoryTelemetry,
        "native evaluation sensors unavailable",
    )
}

fn gib(n: f64) -> u64 {
    (n * GIB as f64).ceil() as u64
}

#[derive(Clone)]
pub struct EvaluationSample {
    pub sensors: Sensors,
    unified: Option<kvalah_platform::UnifiedMemory>,
}

impl EvaluationSample {
    pub fn read(backend: &Backend, cuda_uuid: Option<&str>, at: u64) -> Result<Self> {
        let start = Instant::now();
        let sample = match backend {
            Backend::Cuda => cuda_sample(cuda_uuid, at)?,
            Backend::Mlx => mlx_sample(at)?,
            _ => return Err(unavailable()),
        };
        if start.elapsed() > MAX_SAMPLE_TIME
            || sample.sensors.on_battery.is_none()
            || sample.sensors.on_battery == Some(true) && sample.sensors.battery_pct.is_none()
        {
            return Err(unavailable());
        }
        Ok(sample)
    }

    pub fn vram_free(&self) -> Option<u64> {
        self.sensors
            .vram_total_bytes
            .zip(self.sensors.vram_used_bytes)
            .and_then(|(total, used)| total.checked_sub(used))
    }

    pub fn metrics(&self, policy: &Policy, now: u64) -> Value {
        let age = self
            .sensors
            .ram_observed_at
            .and_then(|sample| now.checked_sub(sample));
        json!({
            "ram_available_bytes":self.sensors.ram_available_bytes,"ram_sample_age_ms":age,
            "vram_free_bytes":self.vram_free(),"vram_total_bytes":self.sensors.vram_total_bytes,
            "gpu_sample_age_ms":self.vram_free().and(age),"temperature_c":self.sensors.temperature_c,
            "fusion_ram_reserve_bytes":gib(policy.min_free_ram_gib),
            "fusion_vram_reserve_bytes":gib(policy.min_free_vram_gib),
            "fusion_worker_limit_bytes":policy.max_worker_mem_gib.map(gib),
            "unified_memory":self.unified.map(|m|json!({
                "version":1,"available_bytes":m.available_bytes,"total_bytes":m.total_bytes,
                "reserve_bytes":gib(policy.min_free_ram_gib).max(768 << 20),"source":"vm_stat",
                "pressure":pressure_name(self.sensors.memory_pressure)
            }))
        })
    }

    pub fn admit(&self, policy: &Policy, required_ram: u64, required_vram: u64) -> Result<()> {
        let available = self.sensors.ram_available_bytes.ok_or_else(unavailable)?;
        let limit = policy.max_worker_mem_gib.map_or(u64::MAX, gib);
        let reserve = gib(policy.min_free_ram_gib);
        let (ram, ram_reserve, ram_code) = match self.unified {
            Some(m) => {
                let reserve = reserve.max(768 << 20);
                (
                    available
                        .saturating_sub(reserve)
                        .min(m.total_bytes * 3 / 5)
                        .min(limit),
                    reserve,
                    ErrorCode::InsufficientUnifiedMemory,
                )
            }
            None => (
                available.saturating_sub(reserve),
                reserve,
                ErrorCode::Paused,
            ),
        };
        if self.sensors.memory_pressure != Some(MemoryPressure::Normal)
            || available < ram_reserve
            || ram < required_ram
        {
            return Err(KvalahError::new(
                ram_code,
                format!(
                    "evaluation RAM budget {ram} bytes, required {required_ram} bytes, pressure {:?}",
                    self.sensors.memory_pressure
                ),
            ));
        }
        if self.unified.is_none() {
            let free = self.vram_free().ok_or_else(unavailable)?;
            let reserve = gib(policy.min_free_vram_gib);
            let vram = free.saturating_sub(reserve).min(limit);
            if free < reserve || vram < required_vram {
                return Err(KvalahError::new(
                    ErrorCode::Paused,
                    format!("evaluation VRAM budget {vram} bytes, required {required_vram} bytes"),
                ));
            }
        }
        Ok(())
    }

    pub fn admit_cold(&self, policy: &Policy, requirements: &Requirements) -> Result<()> {
        self.admit(policy, requirements.ram_bytes, requirements.vram_bytes)
    }

    pub fn pressure(&self) -> &'static str {
        pressure_name(self.sensors.memory_pressure)
    }
}

fn pressure_name(pressure: Option<MemoryPressure>) -> &'static str {
    match pressure {
        Some(MemoryPressure::Normal) => "normal",
        Some(MemoryPressure::Warning) => "warning",
        Some(MemoryPressure::Critical) => "critical",
        _ => "unknown",
    }
}

fn mlx_sample(at: u64) -> Result<EvaluationSample> {
    let m = kvalah_platform::unified_memory().map_err(|_| unavailable())?;
    let a = kvalah_platform::host_activity();
    let pressure = match m.pressure {
        UnifiedPressure::Normal => MemoryPressure::Normal,
        UnifiedPressure::Warning => MemoryPressure::Warning,
        UnifiedPressure::Critical => MemoryPressure::Critical,
    };
    Ok(EvaluationSample {
        sensors: Sensors {
            on_battery: a.on_battery.value(),
            battery_pct: a.battery_percent.value(),
            idle_s: a.idle_seconds.value(),
            memory_pressure: Some(pressure),
            ram_available_bytes: Some(m.available_bytes),
            ram_observed_at: Some(at),
            ..Default::default()
        },
        unified: Some(m),
    })
}

pub(super) fn transfer_sensors(at: u64) -> Result<Sensors> {
    #[cfg(windows)]
    {
        cpu_sensors(at)
    }
    #[cfg(target_os = "macos")]
    {
        Ok(mlx_sample(at)?.sensors)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = at;
        Err(unavailable())
    }
}

#[cfg(windows)]
fn cpu_sensors(at: u64) -> Result<Sensors> {
    use kvalah_platform::windows_sensors;
    let ram = windows_sensors::memory().map_err(|_| unavailable())?;
    let a = kvalah_platform::host_activity();
    Ok(Sensors {
        on_battery: a.on_battery.value(),
        battery_pct: a.battery_percent.value(),
        idle_s: a.idle_seconds.value(),
        game: a.game.value(),
        fullscreen: a.fullscreen.value().unwrap_or_default(),
        memory_pressure: Some(if ram.low {
            MemoryPressure::Critical
        } else {
            MemoryPressure::Normal
        }),
        ram_available_bytes: Some(ram.available_bytes),
        ram_observed_at: Some(at),
        ..Default::default()
    })
}

#[cfg(windows)]
fn cuda_sample(uuid: Option<&str>, at: u64) -> Result<EvaluationSample> {
    use kvalah_platform::windows_sensors::NvidiaGpu;
    let gpu = NvidiaGpu::open(uuid.ok_or_else(unavailable)?)
        .and_then(|gpu| gpu.sample())
        .map_err(|_| unavailable())?;
    Ok(EvaluationSample {
        sensors: Sensors {
            temperature_c: Some(f64::from(gpu.temperature_c)),
            vram_total_bytes: Some(gpu.total_bytes),
            vram_used_bytes: Some(gpu.total_bytes - gpu.free_bytes),
            ..cpu_sensors(at)?
        },
        unified: None,
    })
}

#[cfg(not(windows))]
fn cuda_sample(_: Option<&str>, _: u64) -> Result<EvaluationSample> {
    Err(unavailable())
}

#[test]
fn evaluation_checks_the_policy_vram_reserve_and_pressure() {
    let policy = Policy {
        min_free_ram_gib: 1.0,
        min_free_vram_gib: 1.5,
        ..Policy::default()
    };
    let mut sample = EvaluationSample {
        sensors: Sensors {
            memory_pressure: Some(MemoryPressure::Normal),
            ram_available_bytes: Some(5 * GIB),
            vram_total_bytes: Some(8 * GIB),
            vram_used_bytes: Some(4 * GIB),
            ..Sensors::default()
        },
        unified: None,
    };
    assert!(sample.admit(&policy, 2 * GIB, 2 * GIB).is_ok());
    assert!(sample.admit(&policy, 2 * GIB, 3 * GIB).is_err());
    sample.sensors.memory_pressure = Some(MemoryPressure::Warning);
    assert!(sample.admit(&policy, 0, 0).is_err());
}
