//! Prospective idle credit for an opted-in Windows MT01 scoring job.
//! The existing resource owner is held while a stage is dispatched.

use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use std::{
    io,
    time::{Duration, Instant},
};

const BOOK: &str = "mt01-duty-v1.json";
const LOCK: &str = ".mt01-duty-lock";
const LIMIT: u64 = 512;
// Reserve the entire existing physical session horizon before an unknown
// dispatch. Verified completion replaces this reservation with measured debt.
const DISPATCH_RESERVATION: u64 = 1_500_000 * 100;
const MAX_SAMPLE_GAP_MS: u64 = 500;
const MAX_WAIT_POLL_MS: u64 = 60;

fn invalid() -> io::Error {
    io::Error::other("MT01 duty checkpoint conflict")
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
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

/// Inspect the durable book while the caller holds the same resource lock used
/// by a score dispatch. No observation interval is credited here.
pub(super) fn clear_under_resource(root: &Directory, fence: u64) -> io::Result<bool> {
    match read(root)? {
        Some(state) => {
            Ok(state.generation <= fence && state.pending.is_none() && state.remaining == 0)
        }
        None => Ok(root.read(LOCK, LIMIT).map_err(io::Error::other)?.is_none()),
    }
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

    fn wait_for_sample(&self) -> Option<Duration> {
        if self.remaining == 0 {
            return None;
        }
        let cap = u64::from(self.previous.map_or(0, |(_, cap)| cap));
        let ms = if cap == 0 {
            MAX_WAIT_POLL_MS
        } else {
            self.remaining.div_ceil(cap).min(MAX_WAIT_POLL_MS)
        };
        Some(Duration::from_millis(ms))
    }
}

// These samples own no GPU lease. A generation change invalidates all
// unpublished credit, including a job that both enters and exits between
// observations. Competing observers compare the same persistent checkpoint.
/// Called while the resource lock is held, after the matching supervisor has
/// proved its Windows Job is empty. The lifetime is an upper bound on any
/// pending frame. Without a dispatch the reserved phase proves zero work.
pub(super) fn reconcile_drained(
    root: &Directory,
    generation: u64,
    lifetime: Option<Duration>,
) -> io::Result<Option<u64>> {
    let lock = root.lock_file(LOCK).map_err(io::Error::other)?;
    lock.lock()?;
    let Some(mut state) = read(root)? else {
        return Ok(None);
    };
    let Some(sequence) = state.pending else {
        return Ok(None);
    };
    if state.generation != generation || lifetime.is_none() && sequence != 0 {
        return Err(invalid());
    }
    let units = lifetime.map_or(0, upper_bound);
    state.pending = None;
    state.completed = Some(sequence);
    state.remaining = units;
    root.replace(BOOK, &serde_json::to_vec(&state)?)
        .map_err(io::Error::other)?;
    Ok(Some(units))
}

fn upper_bound(duration: Duration) -> u64 {
    duration
        .as_nanos()
        .div_ceil(1_000_000)
        .max(1)
        .saturating_mul(100)
        .min(u128::from(DISPATCH_RESERVATION)) as u64
}

#[derive(Default)]
pub(super) struct IdleDuty {
    sample: Option<IdleSample>,
}

struct IdleSample {
    fence: u64,
    saved: Checkpoint,
    credit: Credit,
    checkpoint_at: u64,
}

pub(super) struct IdleProgress {
    pub fence: u64,
    pub remaining: u64,
    pub credited: u64,
}

impl IdleDuty {
    pub(super) fn poll(
        &mut self,
        root: &Directory,
        now: u64,
        cap: Option<u8>,
    ) -> io::Result<Option<IdleProgress>> {
        // Do not create the book or its initialization marker before the
        // first real scoring owner. A missing initialized book is an error.
        if read(root)?.is_none() {
            if root.read(LOCK, LIMIT).map_err(io::Error::other)?.is_some() {
                return Err(invalid());
            }
            return Ok(Some(IdleProgress {
                fence: 0,
                remaining: 0,
                credited: 0,
            }));
        }

        let progress = crate::ownership::memory_idle_observation(root, |fence| {
            let current = read(root)?.ok_or_else(invalid)?;
            if current.pending.is_some() || current.generation > fence {
                return Err(invalid());
            }

            let sample = self
                .sample
                .get_or_insert_with(|| IdleSample::new(fence, current.clone(), now));
            if sample.fence != fence || sample.saved != current {
                *sample = IdleSample::new(fence, current, now);
            }
            if let Some(cap) = cap {
                sample.credit.observe(now, cap)?;
            }
            let remaining = sample.credit.remaining;
            let mut credited = 0;
            if remaining < sample.saved.remaining
                && (cap.is_none()
                    || remaining == 0
                    || now.saturating_sub(sample.checkpoint_at) >= 2_000)
            {
                let lock = root.lock_file(LOCK).map_err(io::Error::other)?;
                lock.lock()?;
                let durable = read(root)?.ok_or_else(invalid)?;
                if durable != sample.saved {
                    return Err(invalid());
                }
                credited = durable.remaining - remaining;
                let next = Checkpoint {
                    remaining,
                    ..durable
                };
                let bytes = serde_json::to_vec(&next)?;
                root.replace(BOOK, &bytes).map_err(io::Error::other)?;
                sample.saved = next;
                sample.checkpoint_at = now;
            }
            Ok(IdleProgress {
                fence,
                remaining,
                credited,
            })
        })?;
        if progress.is_none() {
            self.sample = None;
        }
        Ok(progress)
    }
}

impl IdleSample {
    fn new(fence: u64, saved: Checkpoint, now: u64) -> Self {
        let credit = Credit::new(saved.remaining);
        Self {
            fence,
            saved,
            credit,
            checkpoint_at: now,
        }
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
            || old
                .as_ref()
                .is_some_and(|s| generation <= s.generation || s.pending.is_some())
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

    /// Wake by the point at which the last verified share could settle the
    /// remaining balance. Only the next observation can actually settle it.
    pub(super) fn wait_for_sample(&self) -> Option<Duration> {
        self.credit.wait_for_sample()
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
        let units = upper_bound(duration);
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
    fn polls_near_payoff_without_crediting_a_prediction() -> io::Result<()> {
        let mut credit = Credit::new(251);
        assert_eq!(credit.wait_for_sample(), Some(Duration::from_millis(60)));
        credit.observe(1_000, 25)?;
        assert_eq!(credit.wait_for_sample(), Some(Duration::from_millis(11)));
        assert_eq!(credit.remaining, 251);
        credit.observe(1_011, 10)?;
        assert_eq!(credit.remaining, 141);
        assert_eq!(credit.wait_for_sample(), Some(Duration::from_millis(15)));
        credit.observe(1_026, 0)?;
        assert_eq!(credit.remaining, 141);
        assert_eq!(credit.wait_for_sample(), Some(Duration::from_millis(60)));
        credit.observe(1_800, 25)?;
        assert_eq!(credit.remaining, 141);
        credit.observe(1_806, 25)?;
        assert_eq!(credit.wait_for_sample(), None);
        Ok(())
    }

    fn idle_fixture() -> io::Result<(tempfile::TempDir, Directory)> {
        let work = tempfile::tempdir()?;
        let lease =
            crate::ownership::Lease::take(work.path(), kvalah_scheduler::Workload::Evaluation)?;
        lease.quiesced()?;
        let open = || Directory::open(work.path()).map_err(io::Error::other);
        let mut old = Duty::take(open()?, 1)?;
        old.reserve(0)?;
        old.complete(0, 100_000)?;
        let root = open()?;
        Ok((work, root))
    }

    #[test]
    fn idle_sampling_commits_once_across_competing_observers() -> io::Result<()> {
        let (_work, root) = idle_fixture()?;
        let mut first = IdleDuty::default();
        let mut second = IdleDuty::default();
        for time in [0, 250, 500, 750, 1000] {
            first.poll(&root, time, Some(25))?;
            second.poll(&root, time, Some(25))?;
        }
        assert_eq!(read(&root)?.unwrap().remaining, 100_000);
        assert_eq!(first.poll(&root, 1000, None)?.unwrap().credited, 25_000);
        assert_eq!(second.poll(&root, 1000, None)?.unwrap().credited, 0);
        assert_eq!(read(&root)?.unwrap().remaining, 75_000);

        let mut resumed = IdleDuty::default();
        resumed.poll(&root, 5000, Some(25))?;
        resumed.poll(&root, 5500, Some(25))?;
        assert_eq!(resumed.poll(&root, 5500, None)?.unwrap().credited, 12_500);
        assert_eq!(read(&root)?.unwrap().remaining, 62_500);
        Ok(())
    }

    #[test]
    fn idle_sampling_discards_unpublished_credit_across_an_owner() -> io::Result<()> {
        let (work, root) = idle_fixture()?;
        let mut idle = IdleDuty::default();
        idle.poll(&root, 0, Some(25))?;
        idle.poll(&root, 300, Some(25))?;
        let another =
            crate::ownership::Lease::take(work.path(), kvalah_scheduler::Workload::ModelTransfer)?;
        // Even a checkpoint racing with the owner grants no credit.
        assert!(idle.poll(&root, 400, None)?.is_none());
        another.quiesced()?;
        assert_eq!(idle.poll(&root, 500, None)?.unwrap().credited, 0);
        assert_eq!(read(&root)?.unwrap().remaining, 100_000);

        idle.poll(&root, 600, Some(25))?;
        idle.poll(&root, 700, Some(25))?;
        crate::ownership::Lease::take(work.path(), kvalah_scheduler::Workload::Evaluation)?
            .quiesced()?;
        // A job entered and left between samples. There was no visible
        // contention at either endpoint, but the fence changed.
        assert_eq!(idle.poll(&root, 800, None)?.unwrap().credited, 0);
        assert_eq!(read(&root)?.unwrap().remaining, 100_000);
        Ok(())
    }

    #[test]
    fn idle_sampling_does_not_discount_a_pending_dispatch() -> io::Result<()> {
        let work = tempfile::tempdir()?;
        crate::ownership::Lease::take(work.path(), kvalah_scheduler::Workload::Evaluation)?
            .quiesced()?;
        let open = || Directory::open(work.path()).map_err(io::Error::other);
        let mut duty = Duty::take(open()?, 1)?;
        duty.reserve(0)?;
        let mut idle = IdleDuty::default();
        assert!(idle.poll(&open()?, 100, Some(25)).is_err());
        let old = read(&open()?)?.unwrap();
        assert_eq!(old.pending, Some(0));
        assert_eq!(old.remaining, DISPATCH_RESERVATION);
        Ok(())
    }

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
    fn predispatch_proof_cannot_release_a_later_frame() -> io::Result<()> {
        let work = tempfile::tempdir()?;
        let root = Directory::open(work.path()).map_err(io::Error::other)?;
        let mut duty = Duty::take(root.try_clone().map_err(io::Error::other)?, 1)?;
        duty.reserve(0)?;
        assert_eq!(reconcile_drained(&root, 1, None)?, Some(0));
        let mut duty = Duty::take(root.try_clone().map_err(io::Error::other)?, 2)?;
        duty.reserve(1)?;
        assert!(reconcile_drained(&root, 2, None).is_err());
        assert_eq!(read(&root)?.unwrap().pending, Some(1));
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

        assert!(Duty::take(open()?, 2).is_err());
        assert!(reconcile_drained(&open()?, 2, Some(Duration::from_secs(1))).is_err());
        assert_eq!(read(&open()?)?.unwrap().remaining, DISPATCH_RESERVATION);
        assert_eq!(
            reconcile_drained(&open()?, 1, Some(Duration::from_millis(125)))?,
            Some(12_500)
        );
        assert_eq!(reconcile_drained(&open()?, 1, None)?, None);
        let mut second = Duty::take(open()?, 2)?;
        assert_eq!(second.remaining(), 12_500);
        assert!(second.reserve(0).is_err());
        assert!(Duty::take(open()?, 2).is_err());
        for sample in 0..=2 {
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
