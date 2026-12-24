//! Measured TLS bytes for locally authorized MT01 transfers.
//! An unresolved reservation is charged at its full upper bound.

use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::time::Instant;
use std::{collections::BTreeMap, io};

pub(crate) mod calibration;
pub(crate) mod review;

// Only the isolated calibration uses this ledger on other platforms.
#[cfg(any(test, windows, all(target_os = "macos", target_arch = "aarch64")))]
mod host;
#[cfg(any(test, windows, all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) use host::*;

const FILE: &str = "mt01-lab-traffic-v1.json";
const LIMIT: usize = 65536;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    day: u32,
    operations: BTreeMap<String, Charge>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Charge {
    reserved: u64,
    settled: Option<u64>,
}

fn denied() -> io::Error {
    io::Error::other("MT01 traffic authority rejected the operation")
}

impl Ledger {
    fn roll(&mut self, day: u32) -> io::Result<()> {
        if day < self.day {
            return Err(denied());
        }
        if day > self.day {
            self.day = day;
            // Outstanding transfers carry their full bounds into the next day.
            self.operations.retain(|_, charge| charge.settled.is_none());
        }
        Ok(())
    }

    #[cfg(any(test, windows, all(target_os = "macos", target_arch = "aarch64")))]
    fn reserve(&mut self, id: &str, available: u64, request: u64) -> io::Result<u64> {
        if self.operations.contains_key(id) || request == 0 {
            return Err(denied());
        }
        let reserved = available.saturating_sub(self.charged()?).min(request);
        if reserved == 0 {
            return Err(io::Error::other("MT01 local daily traffic quota exhausted"));
        }
        self.hold(id, reserved);
        Ok(reserved)
    }

    fn charged(&self) -> io::Result<u64> {
        self.operations.values().try_fold(0_u64, |total, entry| {
            let bytes = entry.settled.unwrap_or(entry.reserved);
            if entry.reserved == 0 || bytes > entry.reserved {
                return Err(denied());
            }
            total.checked_add(bytes).ok_or_else(denied)
        })
    }

    fn reserve_exact(&mut self, available: u64, requests: &[(&str, u64)]) -> io::Result<()> {
        let mut ids = BTreeSet::new();
        if requests.is_empty()
            || requests.iter().any(|&(id, bytes)| {
                bytes == 0 || self.operations.contains_key(id) || !ids.insert(id)
            })
        {
            return Err(denied());
        }
        let requested = requests
            .iter()
            .try_fold(0u64, |sum, &(_, amount)| sum.checked_add(amount))
            .ok_or_else(denied)?;
        if requested > available.saturating_sub(self.charged()?) {
            return Err(io::Error::other(
                "MT01 aggregate traffic reservation exceeds remaining quota",
            ));
        }
        for &(id, bytes) in requests {
            self.hold(id, bytes);
        }
        Ok(())
    }

    fn hold(&mut self, id: &str, reserved: u64) {
        self.operations.insert(
            id.into(),
            Charge {
                reserved,
                settled: None,
            },
        );
    }

    fn finish(&mut self, id: &str, actual: Option<u64>) -> io::Result<()> {
        let record = self.operations.get_mut(id).ok_or_else(denied)?;
        let bytes = actual.unwrap_or(record.reserved);
        if bytes > record.reserved || record.settled.is_some_and(|prior| prior != bytes) {
            return Err(denied());
        }
        record.settled = Some(bytes);
        Ok(())
    }
}

fn transaction_at<T>(
    root: &Directory,
    local_day: impl FnOnce() -> io::Result<u32>,
    f: impl FnOnce(&mut Ledger) -> io::Result<T>,
) -> io::Result<T> {
    let (output, _) = transaction_recorded_at(root, local_day, false, f)?;
    Ok(output)
}

/// Original bytes from the same lock and atomic commit used to apply a charge.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerWrite {
    pub day: u32,
    pub pid: u32,
    pub durable_elapsed_ns: u64,
    pub before: Option<String>,
    pub after: String,
}

fn transaction_recorded_at<T>(
    root: &Directory,
    local_day: impl FnOnce() -> io::Result<u32>,
    record: bool,
    f: impl FnOnce(&mut Ledger) -> io::Result<T>,
) -> io::Result<(T, Option<LedgerWrite>)> {
    let lock = root
        .lock_file(".compute-budget-lock")
        .map_err(io::Error::other)?;
    lock.lock()?;
    let old = root.read(FILE, LIMIT as u64).map_err(io::Error::other)?;
    let mut state: Ledger = old
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()?
        .unwrap_or_default();
    let day = local_day()?;
    state.roll(day)?;
    let result = f(&mut state)?;
    let bytes = serde_json::to_vec(&state)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::other("MT01 traffic ledger capacity reached"));
    }
    match old.as_deref() {
        Some(old) if old != bytes => root.replace(FILE, &bytes).map_err(io::Error::other)?,
        None => root.create(FILE, &bytes).map_err(io::Error::other)?,
        _ => {}
    }
    // The clock is meaningful only within the producing process.
    static CLOCK: OnceLock<Instant> = OnceLock::new();
    let observation = record
        .then(|| -> io::Result<LedgerWrite> {
            let durable_elapsed_ns = CLOCK
                .get_or_init(Instant::now)
                .elapsed()
                .as_nanos()
                .try_into()
                .map_err(io::Error::other)?;
            Ok(LedgerWrite {
                day,
                pid: std::process::id(),
                durable_elapsed_ns,
                before: old
                    .map(String::from_utf8)
                    .transpose()
                    .map_err(io::Error::other)?,
                after: String::from_utf8(bytes).map_err(io::Error::other)?,
            })
        })
        .transpose()?;
    Ok((result, observation))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_limits_concurrent_usage_and_finish_is_idempotent() -> io::Result<()> {
        let mut ledger = Ledger::default();
        ledger.roll(7)?;
        assert_eq!(ledger.reserve("earlier", 10, 8)?, 8);
        assert_eq!(ledger.reserve("peer", 10, 5)?, 2);
        assert!(ledger.reserve("blocked", 10, 1).is_err());
        assert!(ledger.finish("peer", Some(3)).is_err());
        ledger.finish("earlier", Some(4))?;
        ledger.finish("earlier", Some(4))?;
        assert!(ledger.finish("earlier", Some(1)).is_err());
        assert!(ledger.reserve("earlier", 10, 3).is_err());
        assert_eq!(ledger.reserve("remainder", 10, 9)?, 4);
        Ok(())
    }

    #[test]
    fn rollover_keeps_pending_traffic_and_rejects_backward_day() -> io::Result<()> {
        let mut ledger = Ledger::default();
        ledger.roll(7)?;
        ledger.reserve("done", 10, 3)?;
        ledger.finish("done", Some(2))?;
        ledger.reserve("pending", 10, 7)?;
        assert!(ledger.roll(6).is_err());
        ledger.roll(8)?;
        assert_eq!(ledger.reserve("new", 10, 10)?, 3);
        ledger.finish("pending", None)?;
        assert!(ledger.reserve("over", 10, 1).is_err());
        Ok(())
    }

    #[test]
    fn aggregate_reservation_is_atomic_across_restart_and_competing_requests() -> io::Result<()> {
        let temp = kvalah_platform::private_tempdir().map_err(io::Error::other)?;
        let root = Directory::open(temp.path()).map_err(io::Error::other)?;
        assert!(reserve_exact(&root, 10, &[("rog", 4), ("mac", 4), ("s21", 3)]).is_err());
        assert!(reserve_exact(&root, 10, &[("rog", 1), ("rog", 1)]).is_err());
        reserve_exact(&root, 10, &[("rog", 4), ("mac", 3), ("s21", 3)])?;
        let reopened = Directory::open(temp.path()).map_err(io::Error::other)?;
        assert!(reserve_exact(&reopened, 10, &[("competing", 1)]).is_err());
        finish(&root, "rog", 3)?;
        finish(&reopened, "rog", 3)?;
        assert!(finish(&reopened, "rog", 2).is_err());
        reserve_exact(&reopened, 10, &[("competing", 1)])?;
        Ok(())
    }

    #[test]
    fn read_only_preflight_respects_pending_and_settled_bytes() -> io::Result<()> {
        let temp = kvalah_platform::private_tempdir().map_err(io::Error::other)?;
        let root = Directory::open(temp.path()).map_err(io::Error::other)?;
        reserve_exact(&root, 10, &[("pending", 6)])?;
        let before = root.read(FILE, LIMIT as u64).map_err(io::Error::other)?;
        assert!(check_available(&root, "next", 10, 5).is_err());
        assert!(check_available(&root, "pending", 10, 1).is_err());
        check_available(&root, "next", 10, 4)?;
        assert_eq!(
            root.read(FILE, LIMIT as u64).map_err(io::Error::other)?,
            before
        );
        finish(&root, "pending", 2)?;
        check_available(&root, "next", 10, 8)?;
        assert!(check_available(&root, "next", 10, 9).is_err());
        reserve_exact(&root, 10, &[("next", 8)])?;
        Ok(())
    }

    #[test]
    fn restart_observes_reservation_without_a_final_message() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let open = || Directory::open(temp.path()).map_err(io::Error::other);
        assert_eq!(reserve(&open()?, "unfinished", 6, 6)?, 6);
        assert!(reserve(&open()?, "later", 6, 1).is_err());
        finish_uncertain(&open()?, "unfinished")?;
        finish_uncertain(&open()?, "unfinished")?;
        assert!(reserve(&open()?, "later", 6, 1).is_err());
        Ok(())
    }

    #[test]
    fn zero_wire_settlement_releases_the_persisted_bound_after_midnight() -> io::Result<()> {
        const BOUND: u64 = 1_846_033;
        const FIRST_DAY: u32 = 20_808;
        let uncertain = kvalah_platform::private_tempdir().map_err(io::Error::other)?;
        let book = Directory::open(uncertain.path()).map_err(io::Error::other)?;
        transaction_at(
            &book,
            || Ok(FIRST_DAY),
            |ledger| ledger.reserve_exact(BOUND, &[("unfinished", BOUND)]),
        )?;
        transaction_at(
            &book,
            || Ok(FIRST_DAY + 1),
            |ledger| {
                ledger.finish("unfinished", None)?;
                assert_eq!(ledger.charged()?, BOUND);
                assert!(ledger.finish("unfinished", Some(0)).is_err());
                Ok(())
            },
        )?;

        let temp = kvalah_platform::private_tempdir().map_err(io::Error::other)?;
        let open = || Directory::open(temp.path()).map_err(io::Error::other);
        transaction_at(
            &open()?,
            || Ok(FIRST_DAY),
            |book| book.reserve_exact(BOUND, &[("unopened", BOUND)]),
        )?;
        let competing = |book: &mut Ledger| book.reserve_exact(BOUND, &[("competing", 1)]);
        assert!(transaction_at(&open()?, || Ok(FIRST_DAY + 1), competing).is_err());
        assert!(transaction_at(&open()?, || Ok(FIRST_DAY - 1), competing).is_err());
        let zero_wire = |book: &mut Ledger| book.finish("unopened", Some(0));
        transaction_at(&open()?, || Ok(FIRST_DAY + 1), zero_wire)?;
        transaction_at(&open()?, || Ok(FIRST_DAY + 1), zero_wire)?;
        transaction_at(
            &open()?,
            || Ok(FIRST_DAY + 1),
            |book| {
                assert_eq!(book.charged()?, 0);
                assert!(book.finish("unopened", Some(1)).is_err());
                assert!(book.reserve_exact(BOUND, &[("unopened", BOUND)]).is_err());
                book.reserve_exact(BOUND, &[("next", BOUND)])
            },
        )?;
        Ok(())
    }

    #[test]
    fn records_the_atomic_before_and_after_bytes_across_day_and_restart() -> io::Result<()> {
        let temp = kvalah_platform::private_tempdir().map_err(io::Error::other)?;
        let open = || Directory::open(temp.path()).map_err(io::Error::other);
        let raw = |root: &Directory| root.read(FILE, LIMIT as u64).map_err(io::Error::other);
        let root = open()?;
        let (_, held) = transaction_recorded_at(
            &root,
            || Ok(7),
            true,
            |ledger| ledger.reserve_exact(10, &[("unopened", 10)]),
        )?;
        let held = held.ok_or_else(denied)?;
        let before = raw(&root)?.ok_or_else(denied)?;
        assert_eq!(held.day, 7);
        assert!(held.before.is_none());
        assert_eq!(held.after.as_bytes(), before);
        drop(root);

        let reopened = open()?;
        assert!(
            transaction_recorded_at(
                &reopened,
                || Ok(6),
                true,
                |ledger| ledger.finish("unopened", Some(0))
            )
            .is_err()
        );
        assert_eq!(raw(&reopened)?.as_deref(), Some(before.as_slice()));
        let (_, settled) = transaction_recorded_at(
            &reopened,
            || Ok(8),
            true,
            |ledger| ledger.finish("unopened", Some(0)),
        )?;
        let settled = settled.ok_or_else(denied)?;
        assert_eq!(settled.day, 8);
        assert_eq!(settled.before.as_deref(), Some(held.after.as_str()));
        assert_eq!(raw(&reopened)?.as_deref(), Some(settled.after.as_bytes()));
        assert_eq!(settled.pid, held.pid);
        assert!(settled.durable_elapsed_ns >= held.durable_elapsed_ns);
        Ok(())
    }
}
