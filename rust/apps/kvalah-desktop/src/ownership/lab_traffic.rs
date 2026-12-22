//! Measured TLS bytes for locally authorized MT01 transfers.
//! An unresolved reservation is charged at its full upper bound.

use super::budget;
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::{collections::BTreeMap, io};

const FILE: &str = "mt01-lab-traffic-v1.json";
const LIMIT: usize = 65536;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    day: u32,
    operations: BTreeMap<String, Charge>,
}

#[derive(Deserialize, Serialize)]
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

fn transaction<T>(root: &Directory, f: impl FnOnce(&mut Ledger) -> io::Result<T>) -> io::Result<T> {
    transaction_at(root, || budget::local_day(budget::now()?), f)
}

fn transaction_at<T>(
    root: &Directory,
    local_day: impl FnOnce() -> io::Result<u32>,
    f: impl FnOnce(&mut Ledger) -> io::Result<T>,
) -> io::Result<T> {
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
    state.roll(local_day()?)?;
    let result = f(&mut state)?;
    let bytes = serde_json::to_vec(&state)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::other("MT01 traffic ledger capacity reached"));
    }
    match old {
        Some(old) if old != bytes => root.replace(FILE, &bytes).map_err(io::Error::other)?,
        None => root.create(FILE, &bytes).map_err(io::Error::other)?,
        _ => {}
    }
    Ok(result)
}

pub(crate) fn reserve(root: &Directory, id: &str, available: u64, request: u64) -> io::Result<u64> {
    transaction(root, |book| book.reserve(id, available, request))
}

pub(crate) fn reserve_exact(
    root: &Directory,
    available: u64,
    requests: &[(&str, u64)],
) -> io::Result<()> {
    transaction(root, |book| book.reserve_exact(available, requests))
}

/// Read the same locally dated budget used by the atomic reservation.
pub(crate) fn check_available(
    root: &Directory,
    id: &str,
    available: u64,
    amount: u64,
) -> io::Result<()> {
    observe(root, |snapshot| {
        snapshot.reserve_exact(available, &[(id, amount)])
    })
}

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) fn remaining(root: &Directory, policy: u64) -> io::Result<u64> {
    observe(root, |snapshot| {
        Ok(policy.saturating_sub(snapshot.charged()?))
    })
}

fn observe<T>(
    root: &Directory,
    inspect: impl FnOnce(&mut Ledger) -> io::Result<T>,
) -> io::Result<T> {
    let lock = root
        .lock_file(".compute-budget-lock")
        .map_err(io::Error::other)?;
    lock.lock()?;
    let old = root.read(FILE, LIMIT as u64).map_err(io::Error::other)?;
    let mut snapshot: Ledger = old
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()?
        .unwrap_or_default();
    snapshot.roll(budget::local_day(budget::now()?)?)?;
    inspect(&mut snapshot)
}

pub(crate) fn finish(root: &Directory, id: &str, actual: u64) -> io::Result<()> {
    transaction(root, |book| book.finish(id, Some(actual)))
}

pub(crate) fn finish_uncertain(root: &Directory, id: &str) -> io::Result<()> {
    transaction(root, |book| {
        if book
            .operations
            .get(id)
            .is_some_and(|state| state.settled.is_none())
        {
            book.finish(id, None)?;
        }
        Ok(())
    })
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
}
