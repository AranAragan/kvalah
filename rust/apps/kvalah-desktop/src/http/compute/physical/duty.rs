//! Prospective idle credit for an opted-in Windows MT01 scoring job.
//! The existing resource owner is held while a stage is dispatched.

use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use std::{io, time::Instant};

const BOOK: &str = "mt01-duty-v1.json";
const LOCK: &str = ".mt01-duty-lock";
const LIMIT: u64 = 512;
// Reserve the entire existing physical session horizon before an unknown
// dispatch. Verified completion replaces this reservation with measured debt.
const DISPATCH_RESERVATION: u64 = 1_500_000 * 100;
const MAX_SAMPLE_GAP_MS: u64 = 500;

fn invalid() -> io::Error {
    io::Error::other("MT01 duty checkpoint conflict")
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    generation: u64,
    remaining: u64,
    pending: Option<u32>,
    completed: Option<u32>,
}

fn read(root: &Directory) -> io::Result<Option<Checkpoint>> {
    let Some(bytes) = root.read(BOOK, LIMIT).map_err(io::Error::other)? else {
        return Ok(None);
    };
    let value: Checkpoint = serde_json::from_slice(&bytes)?;
    if value.generation == 0
        || value.remaining > DISPATCH_RESERVATION
        || value.pending.is_some() && value.remaining != DISPATCH_RESERVATION
        || matches!((value.pending, value.completed), (Some(p), Some(c)) if p <= c)
    {
        return Err(invalid());
    }
    Ok(Some(value))
}

struct Credit {
    remaining: u64,
    previous: Option<(u64, u8)>,
}

impl Credit {
    fn new(remaining: u64) -> Self {
        Self {
            remaining,
            previous: None,
        }
    }

    fn observe(&mut self, at_ms: u64, cap: u8) -> io::Result<()> {
        if cap > 25 {
            return Err(invalid());
        }
        if let Some((then, earlier)) = self.previous {
            let elapsed = at_ms.checked_sub(then).ok_or_else(invalid)?;
            if elapsed <= MAX_SAMPLE_GAP_MS {
                // Both endpoints must permit this interval. A new cap never
                // reprices earlier time and a stale observation pays nothing.
                let allowed = elapsed * u64::from(earlier.min(cap));
                self.remaining = self.remaining.saturating_sub(allowed);
            }
        }
        self.previous = Some((at_ms, cap));
        Ok(())
    }
}

pub(super) struct Duty {
    authority: Directory,
    generation: u64,
    pending: Option<u32>,
    dispatched_at: Option<Instant>,
    credit: Credit,
}

impl Duty {
    pub(super) fn take(root: Directory, generation: u64) -> io::Result<Self> {
        let initialized = root.read(LOCK, LIMIT).map_err(io::Error::other)?.is_some();
        let lock = root.lock_file(LOCK).map_err(io::Error::other)?;
        lock.lock()?;
        let old = read(&root)?;
        if generation == 0
            || old.as_ref().is_some_and(|s| generation <= s.generation)
            || initialized && old.is_none()
        {
            return Err(invalid());
        }
        let remaining = old.as_ref().map_or(0, |state| state.remaining);
        let value = serde_json::to_vec(&Checkpoint {
            generation,
            remaining,
            pending: None,
            completed: None,
        })?;
        if old.is_some() {
            root.replace(BOOK, &value).map_err(io::Error::other)?;
        } else {
            root.create(BOOK, &value).map_err(io::Error::other)?;
        }
        Ok(Self {
            authority: root,
            generation,
            pending: None,
            dispatched_at: None,
            credit: Credit::new(remaining),
        })
    }

    fn persist(&self, update: impl FnOnce(&mut Checkpoint) -> io::Result<()>) -> io::Result<()> {
        let lock = self.authority.lock_file(LOCK).map_err(io::Error::other)?;
        lock.lock()?;
        let mut state = read(&self.authority)?.ok_or_else(invalid)?;
        if state.generation != self.generation || state.pending != self.pending {
            return Err(invalid());
        }
        update(&mut state)?;
        let value = serde_json::to_vec(&state)?;
        self.authority
            .replace(BOOK, &value)
            .map_err(io::Error::other)
    }

    pub(super) fn observe(&mut self, at: u64, cap: u8) -> io::Result<()> {
        if self.pending.is_none() {
            self.credit.observe(at, cap)?;
        }
        Ok(())
    }

    pub(super) fn remaining(&self) -> u64 {
        self.credit.remaining
    }

    pub(super) fn reserve(&mut self, sequence: u32) -> io::Result<()> {
        if self.pending.is_some() || self.remaining() != 0 {
            return Err(invalid());
        }
        let before_dispatch = Instant::now();
        self.persist(|state| {
            if state.completed.is_some_and(|prior| sequence <= prior) {
                return Err(invalid());
            }
            state.pending = Some(sequence);
            state.remaining = DISPATCH_RESERVATION;
            Ok(())
        })?;
        self.pending = Some(sequence);
        self.dispatched_at = Some(before_dispatch);
        Ok(())
    }

    pub(super) fn complete(&mut self, sequence: u32, remaining: u64) -> io::Result<()> {
        if self.pending != Some(sequence) || remaining > DISPATCH_RESERVATION {
            return Err(invalid());
        }
        self.persist(|state| {
            state.pending = None;
            state.completed = Some(sequence);
            state.remaining = remaining;
            Ok(())
        })?;
        self.pending = None;
        self.dispatched_at = None;
        self.credit = Credit::new(remaining);
        Ok(())
    }

    pub(super) fn has_pending_dispatch(&self) -> bool {
        self.pending.is_some()
    }

    /// Replace the reservation only after the caller has proved that the same
    /// owned job is empty. Charge this dispatch's entire observed lifetime at
    /// 100 units per millisecond. Previously settled frames are outside it.
    pub(super) fn account_drained_dispatch(&mut self, ended: Instant) -> io::Result<u64> {
        let sequence = self.pending.ok_or_else(invalid)?;
        let began = self.dispatched_at.ok_or_else(invalid)?;
        let duration = ended.checked_duration_since(began).ok_or_else(invalid)?;
        let millis = duration.as_nanos().div_ceil(1_000_000).max(1);
        let units = millis
            .saturating_mul(100)
            .min(u128::from(DISPATCH_RESERVATION)) as u64;
        self.complete(sequence, units)?;
        Ok(units)
    }

    pub(super) fn checkpoint(&self) -> io::Result<()> {
        if self.pending.is_some() {
            return Err(invalid());
        }
        self.persist(|state| {
            if self.remaining() > state.remaining {
                return Err(invalid());
            }
            state.remaining = self.remaining();
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_cap_credits_only_the_observed_interval() -> io::Result<()> {
        let mut credit = Credit::new(88_768 * 5);
        for (i, cap) in [5, 10, 15, 20, 25, 0, 5].into_iter().enumerate() {
            credit.observe(i as u64 * 250, cap)?;
        }
        assert_eq!(credit.remaining, 88_768 * 5 - 250 * (5 + 10 + 15 + 20));
        let owed = credit.remaining;
        credit.observe(4_000, 25)?;
        assert_eq!(credit.remaining, owed);
        assert!(credit.observe(3_999, 25).is_err());
        assert!(credit.observe(4_001, 26).is_err());
        Ok(())
    }

    #[test]
    fn known_termination_charges_only_this_dispatchs_upper_bound() -> io::Result<()> {
        let work = tempfile::tempdir()?;
        let open = || Directory::open(work.path()).map_err(io::Error::other);
        let mut duty = Duty::take(open()?, 1)?;
        duty.reserve(0)?;
        let began = duty.dispatched_at.ok_or_else(invalid)?;
        assert!(
            duty.account_drained_dispatch(began - std::time::Duration::from_millis(1))
                .is_err()
        );
        assert_eq!(
            read(&open()?)?.expect("reserved checkpoint").remaining,
            DISPATCH_RESERVATION,
        );
        assert_eq!(
            duty.account_drained_dispatch(began + std::time::Duration::from_micros(3_001))?,
            400,
        );
        assert!(!duty.has_pending_dispatch());
        assert_eq!(Duty::take(open()?, 2)?.remaining(), 400);
        Ok(())
    }

    #[test]
    fn restart_preserves_pending_and_verified_debt() -> io::Result<()> {
        let work = tempfile::tempdir()?;
        let open = || Directory::open(work.path()).map_err(io::Error::other);
        let mut first = Duty::take(open()?, 1)?;
        first.reserve(0)?;
        assert!(first.reserve(0).is_err());
        assert!(first.complete(1, 120).is_err());
        drop(first);

        let mut second = Duty::take(open()?, 2)?;
        assert_eq!(second.remaining(), DISPATCH_RESERVATION);
        assert!(second.reserve(0).is_err());
        assert!(Duty::take(open()?, 2).is_err());

        // Test the ordinary persisted transition with a known, completed frame.
        for sample in 0..=12_000 {
            second.observe(sample * 500, 25)?;
        }
        assert_eq!(second.remaining(), 0);
        second.reserve(0)?;
        second.complete(0, 1000)?;
        second.observe(0, 5)?;
        second.observe(100, 25)?;
        second.checkpoint()?;
        drop(second);
        assert_eq!(Duty::take(open()?, 3)?.remaining(), 500);
        Ok(())
    }
}
