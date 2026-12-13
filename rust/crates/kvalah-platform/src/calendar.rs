//! The civil day is an ordinal since 1970, not a duration to use for metering.
const DAY: u64 = 86_400_000;

fn civil(local_ms: u64) -> Option<(u32, u16)> {
    Some((
        (local_ms / DAY).try_into().ok()?,
        ((local_ms % DAY) / 60_000) as u16,
    ))
}

/// Resolve the offset at the instant being observed (including DST folds).
/// An unavailable local calendar must not grant admission or replenish a ledger.
pub fn local(wall_ms: u64) -> Option<(u32, u16)> {
    civil(local_epoch(wall_ms)?)
}

#[cfg(unix)]
fn local_epoch(wall_ms: u64) -> Option<u64> {
    let seconds: libc::time_t = (wall_ms / 1000).try_into().ok()?;
    let mut result = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: input and output are disjoint, correctly aligned and valid for this call.
    if unsafe { libc::localtime_r(&seconds, result.as_mut_ptr()) }.is_null() {
        return None;
    }
    // SAFETY: non-null return from localtime_r initialized the caller-owned tm.
    let offset = unsafe { result.assume_init() }.tm_gmtoff;
    #[cfg(target_pointer_width = "32")]
    let offset = i64::from(offset);
    wall_ms.checked_add_signed(offset.checked_mul(1000)?)
}

#[cfg(windows)]
fn local_epoch(wall_ms: u64) -> Option<u64> {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::Time::{
            FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx,
        },
    };
    const BASE: u64 = 11644473600000;
    let ticks = wall_ms.checked_add(BASE)?.checked_mul(10000)?;
    let mut ft = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // SAFETY: null selects the OS dynamic time zone. All buffers are distinct,
    // initialized stack values and each result is checked before it is consumed.
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc, &mut local) == 0
            || SystemTimeToFileTime(&local, &mut ft) == 0
        {
            return None;
        }
    }
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    (ticks / 10000).checked_sub(BASE)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offset_midnight_gap_and_fold() {
        let t = 20000 * DAY;
        let at = |m: i64, offset: i64| {
            civil(t.checked_add_signed((m + offset) * 60_000).unwrap()).unwrap()
        };
        assert_eq!(at(1260, 180), (20001, 0));
        assert_eq!(at(299, -300), (19999, 1439));
        assert_eq!(at(419, -300), (20000, 119));
        assert_eq!(at(420, -240), (20000, 180));
        assert_eq!(at(330, -240), at(390, -300));
        assert_eq!(civil(u64::MAX), None);
        let (day, minute) = local(t).unwrap();
        assert!((19999..=20000).contains(&day) && minute < 1440);
    }
}
