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

#[derive(Debug)]
struct NvmlError {
    operation: &'static str,
    status: NvmlStatus,
}

impl std::fmt::Display for NvmlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} returned NVML status {}",
            self.operation, self.status
        )
    }
}

impl std::error::Error for NvmlError {}

/// Return the driver status only for errors reported by an NVML operation.
pub fn nvml_status(error: &io::Error) -> Option<i32> {
    error
        .get_ref()?
        .downcast_ref::<NvmlError>()
        .map(|error| error.status)
}

/// Identify the driver error for which reopening an NVML client can help.
pub fn nvml_utilization_unknown(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|value| value.downcast_ref::<NvmlError>())
        .is_some_and(|failure| {
            failure.operation == "nvmlDeviceGetUtilizationRates" && failure.status == 999
        })
}

fn check(operation: &'static str, status: NvmlStatus) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::other(NvmlError { operation, status }))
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
    uuid: CString,
    lookup: Lookup,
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

fn lookup_device(lookup: Lookup, uuid: &CStr) -> io::Result<Device> {
    let mut device = ptr::null_mut();
    // SAFETY: the caller retains an initialized NVML library, and both C
    // arguments are valid for the duration of the lookup.
    check("nvmlDeviceGetHandleByUUID", unsafe {
        lookup(uuid.as_ptr(), &mut device)
    })?;
    if device.is_null() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(device)
}

type NvmlObserver<'a> =
    dyn FnMut(&'static str, Option<std::time::Duration>, bool, Option<i32>) + 'a;

fn observe_nvml<T>(
    observer: &mut Option<&mut NvmlObserver<'_>>,
    operation: &'static str,
    call: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let Some(observer) = observer.as_deref_mut() else {
        return call();
    };
    observer(operation, None, false, None);
    let started = std::time::Instant::now();
    let result = call();
    observer(
        operation,
        Some(started.elapsed()),
        result.is_ok(),
        result.as_ref().err().and_then(nvml_status),
    );
    result
}

impl NvidiaGpu {
    pub fn open(uuid: &str) -> io::Result<Self> {
        Self::open_with_observer(uuid, None)
    }

    pub fn open_observed(uuid: &str, observer: &mut NvmlObserver<'_>) -> io::Result<Self> {
        Self::open_with_observer(uuid, Some(observer))
    }

    fn open_with_observer(
        uuid: &str,
        mut observer: Option<&mut NvmlObserver<'_>>,
    ) -> io::Result<Self> {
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
        let library = observe_nvml(&mut observer, "LoadLibraryExW", || {
            // SAFETY: the name is terminated and resolution is limited to System32.
            let module = unsafe {
                LoadLibraryExW(
                    module_name.as_ptr(),
                    ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if module.is_null() {
                Err(io::Error::last_os_error())
            } else {
                Ok(Library(module))
            }
        })?;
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
            observe_nvml(&mut observer, "nvmlInit_v2", || {
                check("nvmlInit_v2", init())
            })?;
            let nvml = Nvml {
                _library: library,
                shutdown,
            };
            let device = observe_nvml(&mut observer, "nvmlDeviceGetHandleByUUID", || {
                lookup_device(lookup, &uuid)
            })?;
            Ok(Self {
                _nvml: nvml,
                uuid,
                lookup,
                device,
                memory,
                utilization,
                temperature,
            })
        }
    }

    /// Obtain a new handle for this GPU inside the initialized NVML session.
    pub fn refresh_handle(&mut self) -> io::Result<()> {
        self.device = lookup_device(self.lookup, &self.uuid)?;
        Ok(())
    }

    pub fn sample(&self) -> io::Result<GpuSample> {
        self.sample_with_observer(None)
    }

    pub fn sample_observed(&self, observer: &mut NvmlObserver<'_>) -> io::Result<GpuSample> {
        self.sample_with_observer(Some(observer))
    }

    fn sample_with_observer(
        &self,
        mut observer: Option<&mut NvmlObserver<'_>>,
    ) -> io::Result<GpuSample> {
        let mut mem = NvmlMemory::default();
        let mut util = NvmlUtilization::default();
        let mut temp = 0;
        // SAFETY: NVML owns the device handle while initialized. The outputs are valid C structs.
        unsafe {
            observe_nvml(&mut observer, "nvmlDeviceGetMemoryInfo", || {
                check(
                    "nvmlDeviceGetMemoryInfo",
                    (self.memory)(self.device, &mut mem),
                )
            })?;
            observe_nvml(&mut observer, "nvmlDeviceGetUtilizationRates", || {
                check(
                    "nvmlDeviceGetUtilizationRates",
                    (self.utilization)(self.device, &mut util),
                )
            })?;
            observe_nvml(&mut observer, "nvmlDeviceGetTemperature", || {
                check(
                    "nvmlDeviceGetTemperature",
                    (self.temperature)(self.device, 0, &mut temp),
                )
            })?;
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
    fn nvml_rebinding_requires_the_pinned_uuid_and_a_nonempty_handle() {
        const UUID: &CStr = c"GPU-01234567-89ab-cdef-0123-456789abcdef";

        unsafe extern "C" fn bound_device(
            uuid: *const std::ffi::c_char,
            output: *mut Device,
        ) -> NvmlStatus {
            // SAFETY: lookup_device provides a live C string and an output pointer.
            if unsafe { CStr::from_ptr(uuid) } != UUID {
                return 2;
            }
            // This tagged pointer is used only for identity comparisons.
            unsafe { *output = ptr::dangling_mut::<u8>().cast() };
            0
        }

        unsafe extern "C" fn no_device(_: *const std::ffi::c_char, _: *mut Device) -> NvmlStatus {
            0
        }

        let handle = lookup_device(bound_device, UUID).unwrap();
        assert_eq!(lookup_device(bound_device, UUID).unwrap(), handle);
        assert!(lookup_device(bound_device, c"GPU-01234567-89ab-cdef-0123-456789abcdee").is_err());
        assert_eq!(
            lookup_device(no_device, UUID).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn nvml_failures_keep_the_driver_status_and_operation() {
        for operation in [
            "nvmlInit_v2",
            "nvmlDeviceGetHandleByUUID",
            "nvmlDeviceGetMemoryInfo",
        ] {
            let error = check(operation, 999).unwrap_err();
            assert_eq!(nvml_status(&error), Some(999));
            assert_eq!(
                error.to_string(),
                format!("{operation} returned NVML status 999")
            );
        }
        assert_eq!(nvml_status(&io::Error::other("NVML status 999")), None);
        assert!(nvml_utilization_unknown(
            &check("nvmlDeviceGetUtilizationRates", 999).unwrap_err()
        ));
        assert!(!nvml_utilization_unknown(
            &check("nvmlDeviceGetMemoryInfo", 999).unwrap_err()
        ));
        assert!(!nvml_utilization_unknown(
            &check("nvmlDeviceGetUtilizationRates", 6).unwrap_err()
        ));
        assert_eq!(nvml_status(&check("nvmlInit_v2", 6).unwrap_err()), Some(6));
    }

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
