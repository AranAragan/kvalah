use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Observation<T> {
    Measured { value: T, at_ms: u64 },
    Unavailable { at_ms: u64 },
    Unsupported,
}

impl<T: Copy> Observation<T> {
    pub fn value(self) -> Option<T> {
        match self {
            Self::Measured { value, .. } => Some(value),
            _ => None,
        }
    }

    pub fn status(self, now_ms: u64, max_age_ms: u64) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::Unavailable { .. } => "unavailable",
            Self::Measured { at_ms, .. } => match now_ms.checked_sub(at_ms) {
                Some(age) if age <= max_age_ms => "measured",
                _ => "stale",
            },
        }
    }
}

pub struct HostActivity {
    pub source: &'static str,
    pub on_battery: Observation<bool>,
    pub battery_percent: Observation<f64>,
    pub idle_seconds: Observation<f64>,
    pub game: Observation<bool>,
    pub fullscreen: Observation<bool>,
}

pub const fn game_supported() -> bool {
    cfg!(windows)
}

#[cfg(any(test, windows, all(target_os = "macos", target_arch = "aarch64")))]
fn observed<T>(value: Option<T>, at_ms: u64) -> Observation<T> {
    match value {
        Some(value) => Observation::Measured { value, at_ms },
        None => Observation::Unavailable { at_ms },
    }
}

pub fn host_activity() -> HostActivity {
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    #[cfg(windows)]
    {
        let activity = crate::windows_sensors::activity();
        HostActivity {
            source: "windows_activity",
            on_battery: observed(activity.on_battery, at),
            battery_percent: observed(activity.battery_pct, at),
            idle_seconds: observed(activity.idle_s, at),
            game: observed(activity.game, at),
            fullscreen: Observation::Measured {
                value: activity.fullscreen,
                at_ms: at,
            },
        }
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let activity = crate::apple_activity();
        HostActivity {
            source: "apple_iops_core_graphics",
            on_battery: observed(activity.on_battery, at),
            battery_percent: observed(activity.battery_pct, at),
            idle_seconds: observed(activity.idle_seconds, at),
            game: Observation::Unsupported,
            fullscreen: Observation::Unsupported,
        }
    }
    #[cfg(not(any(windows, all(target_os = "macos", target_arch = "aarch64"))))]
    {
        let _ = at;
        HostActivity {
            source: "unsupported",
            on_battery: Observation::Unsupported,
            battery_percent: Observation::Unsupported,
            idle_seconds: Observation::Unsupported,
            game: Observation::Unsupported,
            fullscreen: Observation::Unsupported,
        }
    }
}

#[cfg(any(test, target_os = "macos"))]
fn thermal_ready(code: i32) -> bool {
    code == 0
}

/// Poll on each admission and monitoring tick, including in the headless
/// worker which does not depend on a graphical notification loop.
#[cfg(target_os = "macos")]
pub fn background_thermal_ready() -> bool {
    unsafe extern "C" {
        fn kvalah_thermal_state() -> std::ffi::c_int;
    }
    // SAFETY: the linked Foundation bridge takes no pointers, owns its
    // autorelease pool and returns only a scalar. Unknown values fail closed.
    thermal_ready(unsafe { kvalah_thermal_state() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_work_requires_nominal_thermal_state() {
        assert!(thermal_ready(0));
        for code in [-1, 1, 2, 3, 4] {
            assert!(!thermal_ready(code));
        }
    }

    #[test]
    fn false_and_unknown_are_distinct_and_samples_expire() {
        assert_eq!(observed(Some(false), 50).value(), Some(false));
        assert_eq!(observed::<bool>(None, 50).status(51, 20), "unavailable");
        assert_eq!(
            Observation::<bool>::Unsupported.status(51, 20),
            "unsupported"
        );
        assert_eq!(observed(Some(17.0), 50).status(71, 20), "stale");
    }
}
