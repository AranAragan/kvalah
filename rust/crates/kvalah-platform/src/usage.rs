use std::io;
pub struct ProcessUsage {
    pub cpu_us: u64,
    pub peak_rss_bytes: u64,
}

/// Only a definitive OS answer permits recovery. A reused PID remains busy.
#[cfg(unix)]
pub fn process_has_exited(pid: u32) -> io::Result<bool> {
    let pid = libc::pid_t::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid owner PID"))?;
    // SAFETY: signal zero tests existence and never delivers a signal.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(true),
        Some(libc::EPERM) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(windows)]
pub fn process_has_exited(pid: u32) -> io::Result<bool> {
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    if pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid owner PID",
        ));
    }
    // SAFETY: ask for a non-inheritable handle with wait-only access.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return match error.raw_os_error().map(|value| value as u32) {
            Some(ERROR_INVALID_PARAMETER) => Ok(true),
            Some(ERROR_ACCESS_DENIED) => Ok(false),
            _ => Err(error),
        };
    }
    // SAFETY: the wait uses a valid handle and does not block.
    let result = unsafe { WaitForSingleObject(handle, 0) };
    let answer = match result {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    };
    // SAFETY: release the handle opened above exactly once.
    unsafe { CloseHandle(handle) };
    answer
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
        System::Threading::{GetCurrentProcess, GetProcessTimes},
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
    let memory = windows_memory_counters()?;
    let units = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Ok(ProcessUsage {
        cpu_us: (units(kernel) + units(user)) / 10,
        peak_rss_bytes: memory.PeakWorkingSetSize as u64,
    })
}

#[cfg(windows)]
pub fn current_process_working_set() -> io::Result<u64> {
    Ok(windows_memory_counters()?.WorkingSetSize as u64)
}

#[cfg(windows)]
fn windows_memory_counters()
-> io::Result<windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS> {
    use windows_sys::Win32::System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };
    // SAFETY: the pseudo-handle refers to the currently executing process.
    let process = unsafe { GetCurrentProcess() };
    let mut m = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    let size = m.cb;
    // SAFETY: m is writable and cb is its actual byte capacity.
    if unsafe { K32GetProcessMemoryInfo(process, &mut m, size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(m)
}
