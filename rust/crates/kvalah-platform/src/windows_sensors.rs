use std::{
    ffi::{CStr, CString, c_void},
    io, ptr,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, FreeLibrary, HMODULE},
    System::{
        LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        Memory::{
            CreateMemoryResourceNotification, LowMemoryResourceNotification,
            QueryMemoryResourceNotification,
        },
        Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
        RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId},
        SystemInformation::{GetTickCount, GlobalMemoryStatusEx, MEMORYSTATUSEX},
    },
    UI::{
        Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
        Shell::{
            QUNS_ACCEPTS_NOTIFICATIONS, QUNS_APP, QUNS_BUSY, QUNS_NOT_PRESENT,
            QUNS_PRESENTATION_MODE, QUNS_QUIET_TIME, QUNS_RUNNING_D3D_FULL_SCREEN,
            SHQueryUserNotificationState,
        },
    },
};

#[derive(Default, Debug)]
pub struct Activity {
    pub on_battery: Option<bool>,
    pub battery_pct: Option<f64>,
    pub idle_s: Option<f64>,
    pub game: Option<bool>,
    pub fullscreen: bool,
}

fn power(status: SYSTEM_POWER_STATUS) -> (Option<bool>, Option<f64>) {
    let on_battery = match status.ACLineStatus {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    };
    let has_battery = status.BatteryFlag & 0x80 == 0;
    let percent = (has_battery && status.BatteryLifePercent <= 100)
        .then_some(f64::from(status.BatteryLifePercent));
    (on_battery, percent)
}

pub fn activity() -> Activity {
    let mut result = Activity::default();
    let mut power_status = SYSTEM_POWER_STATUS::default();
    // SAFETY: the Windows APIs receive writable outputs of their declared types.
    unsafe {
        if GetSystemPowerStatus(&mut power_status) != 0 {
            (result.on_battery, result.battery_pct) = power(power_status);
        }
        let mut session = 0;
        if ProcessIdToSessionId(std::process::id(), &mut session) == 0
            || session != WTSGetActiveConsoleSessionId()
        {
            // GetLastInputInfo and the Shell query describe only the calling session.
            return result;
        }
        let mut input = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if GetLastInputInfo(&mut input) != 0 {
            let idle_ms = GetTickCount().wrapping_sub(input.dwTime);
            if idle_ms < u32::MAX / 2 {
                result.idle_s = Some(f64::from(idle_ms) / 1_000.0);
            }
        }
        let mut state = 0;
        if SHQueryUserNotificationState(&mut state) >= 0 {
            match state {
                QUNS_RUNNING_D3D_FULL_SCREEN => {
                    result.game = Some(true);
                    result.fullscreen = true;
                }
                QUNS_BUSY | QUNS_PRESENTATION_MODE => {
                    result.game = Some(false);
                    result.fullscreen = true;
                }
                QUNS_NOT_PRESENT | QUNS_ACCEPTS_NOTIFICATIONS | QUNS_QUIET_TIME | QUNS_APP => {
                    result.game = Some(false);
                }
                _ => (),
            }
        }
    }
    result
}

#[derive(Clone, Copy, Debug)]
pub struct Memory {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub low: bool,
}

pub fn memory() -> io::Result<Memory> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: use an initialized Windows status struct and close the owned notification handle.
    unsafe {
        if GlobalMemoryStatusEx(&mut status) == 0 {
            return Err(io::Error::last_os_error());
        }
        if status.ullTotalPhys == 0 || status.ullAvailPhys > status.ullTotalPhys {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let notification = CreateMemoryResourceNotification(LowMemoryResourceNotification);
        if notification.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut low = 0;
        let state = (QueryMemoryResourceNotification(notification, &mut low) == 0)
            .then(io::Error::last_os_error);
        CloseHandle(notification);
        if let Some(error) = state {
            return Err(error);
        }
        Ok(Memory {
            total_bytes: status.ullTotalPhys,
            available_bytes: status.ullAvailPhys,
            low: low != 0,
        })
    }
}

type Device = *mut c_void;
type NvmlStatus = i32;
type Init = unsafe extern "C" fn() -> NvmlStatus;
type Lookup = unsafe extern "C" fn(*const std::ffi::c_char, *mut Device) -> NvmlStatus;
type MemInfo = unsafe extern "C" fn(Device, *mut NvmlMemory) -> NvmlStatus;
type Utilization = unsafe extern "C" fn(Device, *mut NvmlUtilization) -> NvmlStatus;
type Temperature = unsafe extern "C" fn(Device, u32, *mut u32) -> NvmlStatus;

#[derive(Default)]
#[repr(C)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

#[derive(Default)]
#[repr(C)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

struct Library(HMODULE);
impl Library {
    fn symbol(&self, name: &CStr) -> io::Result<unsafe extern "system" fn() -> isize> {
        // SAFETY: self owns the loaded module and name is nul-terminated.
        unsafe { GetProcAddress(self.0, name.as_ptr().cast()) }.ok_or_else(io::Error::last_os_error)
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owner releases exactly one successful LoadLibraryExW.
        unsafe { FreeLibrary(self.0) };
    }
}

struct Nvml {
    _library: Library,
    shutdown: Init,
}

impl Drop for Nvml {
    fn drop(&mut self) {
        // SAFETY: init succeeded and the DLL is still loaded during drop.
        unsafe { (self.shutdown)() };
    }
}

fn check(status: NvmlStatus) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("NVML status {status}")))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct GpuSample {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub utilization_pct: u32,
    pub temperature_c: u32,
}

pub struct NvidiaGpu {
    _nvml: Nvml,
    device: Device,
    memory: MemInfo,
    utilization: Utilization,
    temperature: Temperature,
}

fn valid_uuid(uuid: &str) -> bool {
    uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

impl NvidiaGpu {
    pub fn open(uuid: &str) -> io::Result<Self> {
        let uuid = uuid.strip_prefix("GPU-").unwrap_or(uuid);
        if !valid_uuid(uuid) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid CUDA device UUID",
            ));
        }
        let uuid =
            CString::new(format!("GPU-{}", uuid.to_ascii_lowercase())).expect("validated UUID");
        let module_name: Vec<u16> = "nvml.dll\0".encode_utf16().collect();
        // SAFETY: the module name is terminated and resolution is limited to Windows System32.
        let module = unsafe {
            LoadLibraryExW(
                module_name.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(io::Error::last_os_error());
        }
        let library = Library(module);
        // SAFETY: each symbol uses its published NVIDIA C ABI and is retained with the library.
        unsafe {
            let init: Init = std::mem::transmute(library.symbol(c"nvmlInit_v2")?);
            let shutdown: Init = std::mem::transmute(library.symbol(c"nvmlShutdown")?);
            let lookup: Lookup = std::mem::transmute(library.symbol(c"nvmlDeviceGetHandleByUUID")?);
            let memory: MemInfo = std::mem::transmute(library.symbol(c"nvmlDeviceGetMemoryInfo")?);
            let utilization: Utilization =
                std::mem::transmute(library.symbol(c"nvmlDeviceGetUtilizationRates")?);
            let temperature: Temperature =
                std::mem::transmute(library.symbol(c"nvmlDeviceGetTemperature")?);
            check(init())?;
            let nvml = Nvml {
                _library: library,
                shutdown,
            };
            let mut device = ptr::null_mut();
            check(lookup(uuid.as_ptr(), &mut device))?;
            if device.is_null() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Self {
                _nvml: nvml,
                device,
                memory,
                utilization,
                temperature,
            })
        }
    }

    pub fn sample(&self) -> io::Result<GpuSample> {
        let mut mem = NvmlMemory::default();
        let mut util = NvmlUtilization::default();
        let mut temp = 0;
        // SAFETY: NVML owns the device handle while initialized. The outputs are valid C structs.
        unsafe {
            check((self.memory)(self.device, &mut mem))?;
            check((self.utilization)(self.device, &mut util))?;
            check((self.temperature)(self.device, 0, &mut temp))?;
        }
        if mem.total == 0
            || mem.free > mem.total
            || mem.used > mem.total
            || util.gpu > 100
            || temp > 125
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(GpuSample {
            total_bytes: mem.total,
            used_bytes: mem.used,
            free_bytes: mem.free.min(mem.total - mem.used),
            utilization_pct: util.gpu,
            temperature_c: temp,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_power_and_missing_battery_are_not_valid_readings() {
        assert_eq!(
            power(SYSTEM_POWER_STATUS {
                ACLineStatus: 255,
                BatteryFlag: 255,
                BatteryLifePercent: 255,
                ..Default::default()
            }),
            (None, None)
        );
        assert_eq!(
            power(SYSTEM_POWER_STATUS {
                ACLineStatus: 1,
                BatteryFlag: 128,
                BatteryLifePercent: 50,
                ..Default::default()
            }),
            (Some(false), None)
        );
        assert_eq!(
            power(SYSTEM_POWER_STATUS {
                ACLineStatus: 0,
                BatteryFlag: 2,
                BatteryLifePercent: 48,
                ..Default::default()
            }),
            (Some(true), Some(48.0))
        );
    }

    #[test]
    fn uuid_has_fixed_nvml_shape() {
        assert!(valid_uuid("00112233-4455-6677-8899-aabbccddeeff"));
        assert!(!valid_uuid("00112233445566778899aabbccddeeff"));
        assert!(!valid_uuid("00112233-4455-6677-8899-aabbccddeezz"));
    }
}
