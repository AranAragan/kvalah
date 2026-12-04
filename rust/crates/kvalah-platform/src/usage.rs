use std::io;
pub struct ProcessUsage {
    pub cpu_us: u64,
    pub peak_rss_bytes: u64,
}
#[cfg(unix)]
pub fn process_usage() -> io::Result<ProcessUsage> {
    let mut raw = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage writes one rusage to the aligned buffer for this process.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, raw.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: getrusage succeeded and initialized the complete record.
    let r = unsafe { raw.assume_init() };
    let us = |v: libc::timeval| v.tv_sec as u64 * 1_000_000 + v.tv_usec as u64;
    let peak = r.ru_maxrss as u64;
    Ok(ProcessUsage {
        cpu_us: us(r.ru_utime) + us(r.ru_stime),
        peak_rss_bytes: if cfg!(target_os = "macos") {
            peak
        } else {
            peak * 1024
        },
    })
}
#[cfg(windows)]
pub fn process_usage() -> io::Result<ProcessUsage> {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{GetCurrentProcess, GetProcessTimes},
        },
    };
    // SAFETY: a current-process pseudo-handle is always valid in this process.
    let h = unsafe { GetCurrentProcess() };
    let mut created = FILETIME::default();
    let mut ended = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: all out parameters are distinct initialized structures.
    if unsafe { GetProcessTimes(h, &mut created, &mut ended, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut m = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    let size = m.cb;
    // SAFETY: m is writable and cb is its actual byte capacity.
    if unsafe { K32GetProcessMemoryInfo(h, &mut m, size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let units = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Ok(ProcessUsage {
        cpu_us: (units(kernel) + units(user)) / 10,
        peak_rss_bytes: m.PeakWorkingSetSize as u64,
    })
}
