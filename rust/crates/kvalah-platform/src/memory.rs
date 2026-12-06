use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnifiedPressure {
    Normal,
    Warning,
    Critical,
}

#[derive(Clone, Copy, Debug)]
pub struct UnifiedMemory {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub available_bytes: u64,
    pub pressure: UnifiedPressure,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AppleActivity {
    pub on_battery: Option<bool>,
    pub idle_seconds: Option<f64>,
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub fn apple_activity() -> AppleActivity {
    AppleActivity::default()
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn apple_activity() -> AppleActivity {
    use std::ffi::{CStr, c_char, c_void};

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPSCopyPowerSourcesInfo() -> *const c_void;
        fn IOPSGetProvidingPowerSourceType(info: *const c_void) -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(object: *const c_void);
        fn CFStringGetCString(
            value: *const c_void,
            buffer: *mut c_char,
            capacity: isize,
            encoding: u32,
        ) -> u8;
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event: u32) -> f64;
    }

    // SAFETY: IOPS returns a retained snapshot and a borrowed string. Read the
    // string before releasing the snapshot. CoreGraphics reports aggregate idle time.
    unsafe {
        let info = IOPSCopyPowerSourcesInfo();
        let on_battery = if info.is_null() {
            None
        } else {
            let kind = IOPSGetProvidingPowerSourceType(info);
            let mut buffer = [0; 32];
            let value = if !kind.is_null()
                && CFStringGetCString(kind, buffer.as_mut_ptr(), 32, 0x0800_0100) != 0
            {
                match CStr::from_ptr(buffer.as_ptr()).to_bytes() {
                    b"AC Power" => Some(false),
                    b"Battery Power" | b"UPS Power" => Some(true),
                    _ => None,
                }
            } else {
                None
            };
            CFRelease(info);
            value
        };
        // Combined session state and any input event, as defined by CoreGraphics.
        let idle = CGEventSourceSecondsSinceLastEventType(0, u32::MAX);
        AppleActivity {
            on_battery,
            idle_seconds: (idle.is_finite() && idle >= 0.0).then_some(idle),
        }
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub fn unified_memory() -> io::Result<UnifiedMemory> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Apple Silicon unified memory sensors are unavailable",
    ))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn unified_memory() -> io::Result<UnifiedMemory> {
    use std::{
        ffi::CStr,
        mem::{offset_of, size_of},
        ptr::null_mut,
    };

    fn sysctl<T: Copy>(key: &'static CStr, mut value: T) -> io::Result<T> {
        let mut size = size_of::<T>();
        // SAFETY: the named numeric sysctl receives an initialized buffer of its checked size.
        let result = unsafe {
            libc::sysctlbyname(
                key.as_ptr(),
                (&mut value as *mut T).cast(),
                &mut size,
                null_mut(),
                0,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if size != size_of::<T>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected numeric sysctl size",
            ));
        }
        Ok(value)
    }

    unsafe extern "C" {
        fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;
    }

    let pressure_key = c"kern.memorystatus_vm_pressure_level";
    let pressure_before = sysctl(pressure_key, 0_i32)?;
    let total = sysctl(c"hw.memsize", 0_u64)?;
    // SAFETY: sysconf accepts this constant, and vm_statistics64 contains only integers.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: the buffer and Mach int count use the SDK layout for HOST_VM_INFO64.
    // The host send right is released on both success and error before returning.
    #[allow(deprecated)] // Apple Mach interfaces supplied by libSystem.
    let (status, released) = unsafe {
        let host = libc::mach_host_self();
        let status = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&mut stats as *mut libc::vm_statistics64).cast(),
            &mut count,
        );
        (status, mach_port_deallocate(libc::mach_task_self(), host))
    };
    let minimum = offset_of!(libc::vm_statistics64, external_page_count) + size_of::<u32>();
    if status != libc::KERN_SUCCESS
        || released != libc::KERN_SUCCESS
        || (count as usize * size_of::<libc::integer_t>()) < minimum
        || !matches!(page, 4096 | 16384)
        || total == 0
    {
        return Err(io::Error::other("incomplete Mach VM statistics"));
    }
    let pressure_after = sysctl(pressure_key, 0_i32)?;
    let pressure = if [pressure_before, pressure_after]
        .iter()
        .any(|n| !matches!(n, 1 | 2 | 4))
    {
        return Err(io::Error::other("unknown kernel memory pressure"));
    } else {
        match pressure_before.max(pressure_after) {
            1 => UnifiedPressure::Normal,
            2 => UnifiedPressure::Warning,
            _ => UnifiedPressure::Critical,
        }
    };
    // Mach already includes speculative pages in free_count. Subtract them
    // from file-backed pages to avoid counting the intersection twice.
    let free = u64::from(stats.free_count) * page as u64;
    let reclaimable = if pressure == UnifiedPressure::Normal {
        u64::from(
            stats
                .external_page_count
                .saturating_sub(stats.speculative_count),
        ) * page as u64
    } else {
        0
    };
    let available = free + reclaimable;
    if available > total {
        return Err(io::Error::other("inconsistent unified memory totals"));
    }
    Ok(UnifiedMemory {
        total_bytes: total,
        free_bytes: free,
        available_bytes: available,
        pressure,
    })
}
