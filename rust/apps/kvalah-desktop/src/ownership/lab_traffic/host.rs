//! Reservations against the local device budget on supported physical hosts.
use super::super::budget;
use super::{Directory, FILE, LIMIT, Ledger, io, transaction_at};
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
use super::{LedgerWrite, denied, transaction_recorded_at};

fn transaction<T>(root: &Directory, f: impl FnOnce(&mut Ledger) -> io::Result<T>) -> io::Result<T> {
    transaction_at(root, || budget::local_day(budget::now()?), f)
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

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) fn reserve_exact_recorded(
    root: &Directory,
    available: u64,
    requests: &[(&str, u64)],
) -> io::Result<LedgerWrite> {
    let (_, written) = transaction_recorded_at(
        root,
        || budget::local_day(budget::now()?),
        true,
        |ledger| ledger.reserve_exact(available, requests),
    )?;
    written.ok_or_else(denied)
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

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) fn finish_recorded(root: &Directory, id: &str, actual: u64) -> io::Result<LedgerWrite> {
    let (_, written) = transaction_recorded_at(
        root,
        || budget::local_day(budget::now()?),
        true,
        |ledger| ledger.finish(id, Some(actual)),
    )?;
    written.ok_or_else(denied)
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
