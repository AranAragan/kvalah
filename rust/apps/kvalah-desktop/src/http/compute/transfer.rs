use super::*;
use kvalah_governor::Sensors;
use kvalah_security::{PublicIdentity, SecretStore, WorkerSigningKey};
use std::io::Read;
use zeroize::Zeroizing;

pub(crate) struct TransferIdentity {
    pub(super) device: DeviceId,
    pub(super) keys: Keys,
    pub(super) evaluation_preview: bool,
}

impl TransferIdentity {
    /// Electron sends a bounded frame on the anonymous parent pipe, after
    /// opening the installation key with the platform credential store.
    pub(crate) fn read_from_parent(evaluation_preview: bool) -> io::Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Bootstrap<'a> {
            device: DeviceId,
            public_key: &'a str,
            pkcs8: &'a str,
        }
        let mut input = io::stdin().lock();
        let mut size = [0; 4];
        input.read_exact(&mut size)?;
        let n = u32::from_be_bytes(size) as usize;
        if n == 0 || n > 4096 {
            return Err(io::Error::other("invalid Native Storage identity frame"));
        }
        let mut bytes = Zeroizing::new(vec![0; n]);
        input.read_exact(&mut bytes)?;
        let boot: Bootstrap<'_> = serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::other("invalid Native Storage identity"))?;
        let signing = WorkerSigningKey::from_pkcs8_b64(boot.device.clone(), boot.pkcs8)
            .map_err(io::Error::other)?;
        let public = PublicIdentity::from_spki_b64(boot.public_key).map_err(io::Error::other)?;
        if signing.identity().digest() != public.digest() {
            return Err(io::Error::other(
                "Native Storage public key does not match its credential",
            ));
        }
        Ok(Self {
            device: boot.device,
            keys: Arc::new(signing),
            evaluation_preview,
        })
    }
}

pub(super) enum SensorSource {
    Platform,
    Fixture(Option<Sensors>),
}

impl SensorSource {
    pub(super) fn sample(&self) -> Option<Sensors> {
        match self {
            Self::Platform => Some(platform_sensors()),
            Self::Fixture(value) => value.clone().map(|mut sample| {
                sample.ram_observed_at = None;
                sample
            }),
        }
    }
}

#[cfg(windows)]
fn platform_sensors() -> Sensors {
    use kvalah_platform::windows_sensors;
    use kvalah_scheduler::MemoryPressure;
    let activity = windows_sensors::activity();
    let ram = windows_sensors::memory().ok();
    Sensors {
        on_battery: activity.on_battery,
        battery_pct: activity.battery_pct,
        idle_s: activity.idle_s,
        game: activity.game,
        fullscreen: activity.fullscreen,
        memory_pressure: ram.map(|m| {
            if m.low {
                MemoryPressure::Critical
            } else {
                MemoryPressure::Normal
            }
        }),
        ram_available_bytes: ram.map(|m| m.available_bytes),
        ram_observed_at: ram.map(|_| clock()),
        ..Default::default()
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn platform_sensors() -> Sensors {
    use kvalah_platform::{UnifiedPressure, apple_activity, unified_memory};
    use kvalah_scheduler::MemoryPressure;
    let activity = apple_activity();
    let ram = unified_memory().ok();
    Sensors {
        on_battery: activity.on_battery,
        idle_s: activity.idle_seconds,
        battery_pct: activity.battery_pct,
        memory_pressure: ram.map(|m| match m.pressure {
            UnifiedPressure::Normal => MemoryPressure::Normal,
            UnifiedPressure::Warning => MemoryPressure::Warning,
            UnifiedPressure::Critical => MemoryPressure::Critical,
        }),
        ram_available_bytes: ram.map(|m| m.available_bytes),
        ram_observed_at: ram.map(|_| clock()),
        ..Default::default()
    }
}

#[cfg(not(any(windows, all(target_os = "macos", target_arch = "aarch64"))))]
fn platform_sensors() -> Sensors {
    Sensors::default()
}
