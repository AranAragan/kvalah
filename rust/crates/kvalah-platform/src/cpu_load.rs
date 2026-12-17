//! Host CPU counters sampled only by the opt-in memory lab.
use std::io;

#[derive(PartialEq, Eq)]
pub struct CpuTicks {
    busy: u64,
    total: u64,
}

impl CpuTicks {
    /// The two samples must belong to one host. Regressions are unavailable.
    pub fn busy_percent_since(&self, before: &Self) -> Option<u8> {
        let busy = self.busy.checked_sub(before.busy)?;
        let total = self.total.checked_sub(before.total)?;
        if total == 0 || busy > total {
            return None;
        }
        Some((u128::from(busy) * 100).div_ceil(u128::from(total)) as u8)
    }
}

#[cfg(windows)]
pub fn sample() -> io::Result<CpuTicks> {
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::GetSystemTimes};
    let time =
        |value: FILETIME| (u64::from(value.dwHighDateTime) << 32) | u64::from(value.dwLowDateTime);
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: GetSystemTimes writes to three initialized writable FILETIMEs.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let total = time(kernel).saturating_add(time(user));
    let busy = total
        .checked_sub(time(idle))
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok(CpuTicks { busy, total })
}

#[cfg(target_os = "macos")]
pub fn sample() -> io::Result<CpuTicks> {
    unsafe extern "C" {
        fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;
    }
    let mut data = [0u32; libc::CPU_STATE_MAX as usize];
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: the buffer holds HOST_CPU_LOAD_INFO_COUNT natural_t counters, and
    // host_statistics writes at most that count.
    #[allow(deprecated)] // Apple Mach interfaces supplied by libSystem.
    let (status, released) = unsafe {
        let port = libc::mach_host_self();
        let result = libc::host_statistics(
            port,
            libc::HOST_CPU_LOAD_INFO,
            data.as_mut_ptr().cast(),
            &mut count,
        );
        (result, mach_port_deallocate(libc::mach_task_self(), port))
    };
    if status != libc::KERN_SUCCESS
        || released != libc::KERN_SUCCESS
        || count != libc::HOST_CPU_LOAD_INFO_COUNT
    {
        return Err(io::Error::other("host CPU counters unavailable"));
    }
    let total = data.iter().map(|&value| u64::from(value)).sum::<u64>();
    Ok(CpuTicks {
        busy: total - u64::from(data[libc::CPU_STATE_IDLE as usize]),
        total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_counter_regressions_and_rounds_busy_up() {
        let before = CpuTicks {
            busy: 10,
            total: 100,
        };
        assert_eq!(
            CpuTicks {
                busy: 11,
                total: 130
            }
            .busy_percent_since(&before),
            Some(4)
        );
        assert_eq!(
            CpuTicks {
                busy: 9,
                total: 130
            }
            .busy_percent_since(&before),
            None
        );
        assert_eq!(
            CpuTicks {
                busy: 11,
                total: 100
            }
            .busy_percent_since(&before),
            None
        );
    }
}
