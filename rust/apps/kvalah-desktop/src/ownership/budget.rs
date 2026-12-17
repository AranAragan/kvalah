//! Desktop accounting checkpoint, serialized separately from the resource
//! lock so a running owner can still observe budget changes. No allocator.
use super::Domain;
use kvalah_governor::{DeviceBudget, Ledger};
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

const FILE: &str = "compute-budget-v1.json";
const LIMIT: usize = 65536;
pub(super) fn local_day(at: u64) -> io::Result<u32> {
    kvalah_platform::calendar::local(at)
        .map(|v| v.0)
        .ok_or_else(|| io::Error::other("local calendar unavailable"))
}

pub(super) fn now() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis() as u64)
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    revision: u64,
    settled: u64,
    pending: Option<(u64, u64)>,
    day: u32,
    // Per-profile cumulative high water marks. Old writes must never refund
    // an older snapshot or duplicate a charge on reopening the same profile.
    sources: BTreeMap<String, u64>,
    provider_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_receipt: Option<(u64, [u8; 16])>,
}

pub(super) fn initialize(dir: &Directory) -> io::Result<()> {
    dir.create(FILE, &serde_json::to_vec(&State::default())?)
        .map_err(io::Error::other)
}

fn transaction<T>(dir: &Directory, f: impl FnOnce(&mut State) -> io::Result<T>) -> io::Result<T> {
    let lock = dir
        .lock_file(".compute-budget-lock")
        .map_err(io::Error::other)?;
    lock.lock()?;
    let mut state: State = match dir.read(FILE, LIMIT as u64).map_err(io::Error::other)? {
        Some(bytes) => serde_json::from_slice(&bytes)?,
        None => return Err(io::Error::other("authority ledger missing")),
    };
    let before = serde_json::to_vec(&state)?;
    let result = f(&mut state)?;
    if before != serde_json::to_vec(&state)? {
        state.revision = state
            .revision
            .checked_add(1)
            .ok_or_else(|| io::Error::other("budget revision exhausted"))?;
        let bytes = serde_json::to_vec(&state)?;
        if bytes.len() > LIMIT {
            return Err(io::Error::other("budget capacity reached"));
        }
        dir.replace(FILE, &bytes).map_err(io::Error::other)?;
    }
    Ok(result)
}

impl State {
    fn roll(&mut self, day: u32) {
        if day > self.day {
            self.day = day;
            self.sources.clear();
            self.provider_ms = 0;
        }
    }
    #[cfg(test)]
    fn observe(&mut self, key: &str, ledger: &Ledger, at: u64) -> io::Result<u64> {
        self.record(key, ledger, at, 0)
    }
    fn record(&mut self, key: &str, ledger: &Ledger, at: u64, delta: u64) -> io::Result<u64> {
        self.roll(local_day(at)?);
        if ledger.day > self.day {
            return Err(io::Error::other("future ledger"));
        }
        let snapshot = if ledger.day == self.day {
            ledger.wall_ms
        } else {
            0
        };
        if snapshot != 0 || delta != 0 {
            // Two bound contexts may both start with the same cumulative ledger.
            // Add the new interval under the file lock and keep old snapshots as
            // a floor only. A subsequent read cannot add this interval again.
            let wall = self.sources.entry(key.into()).or_default();
            *wall = wall.saturating_add(delta).max(snapshot);
        }
        let mut used = self
            .sources
            .values()
            .copied()
            .fold(self.provider_ms, u64::saturating_add);
        if let Some((_, started)) = self.pending {
            used = used.saturating_add(at.checked_sub(started).unwrap_or(u64::MAX));
        }
        Ok(used)
    }
    fn finish(&mut self, generation: u64, elapsed: Option<u64>, at: u64) -> io::Result<()> {
        if let Some((owner, started)) = self.pending {
            if generation != owner {
                return Err(io::Error::other("pending budget owner mismatch"));
            }
            self.roll(local_day(at)?);
            // On crash, bill conservatively until terminal proof. Health is not proof.
            let charge = elapsed
                .unwrap_or_else(|| at.checked_sub(started).unwrap_or(u64::MAX))
                .max(1);
            self.provider_ms = self.provider_ms.saturating_add(charge);
            self.settled = owner;
            self.pending = None;
        }
        Ok(())
    }
}

#[cfg(all(
    feature = "memory-transfer-lab",
    any(windows, all(target_os = "macos", target_arch = "aarch64"))
))]
pub(super) fn settle_cache(dir: &Directory, generation: u64) -> io::Result<()> {
    transaction(dir, |s| match s.pending {
        Some((g, _)) if g == generation && s.settled < generation => {
            s.finish(generation, None, now()?)
        }
        None if s.settled == generation => Ok(()),
        _ => Err(io::Error::other("cache accounting generation mismatch")),
    })
}

pub(super) fn check_free(dir: &Directory, generation: u64) -> io::Result<()> {
    transaction(dir, |s| {
        if s.pending.is_some() || s.settled > generation {
            return Err(io::Error::other("unresolved budget owner"));
        }
        Ok(())
    })
}

pub(super) fn begin(dir: &Directory, generation: u64) -> io::Result<()> {
    transaction(dir, |s| {
        if s.pending.is_some() || generation <= s.settled {
            return Err(io::Error::other("budget owner conflict"));
        }
        s.pending = Some((generation, now()?));
        Ok(())
    })
}
pub(super) fn settle(dir: &Directory, generation: u64, elapsed: Option<u64>) -> io::Result<()> {
    transaction(dir, |s| s.finish(generation, elapsed, now()?))
}

/// Capture the source counter without modifying the running Governor's admission policy.
pub(super) fn mark(dir: &Domain, source: &str) -> io::Result<(u32, u64)> {
    let key = format!("{}:{}:{}", dir.id.0, dir.id.1, source);
    transaction(dir, |s| {
        Ok((s.day, s.sources.get(&key).copied().unwrap_or_default()))
    })
}

/// Existing source deltas remain authoritative on normal completion. Only a
/// supervised crash can require a conservative charge for an unreported tail.
pub(super) fn receipt(dir: &Directory, op: &super::recovery::Operation) -> io::Result<()> {
    transaction(dir, |s| {
        let id = (op.generation, op.operation);
        if s.worker_receipt == Some(id) {
            return Ok(());
        }
        if s.pending.is_some() || s.worker_receipt.is_some_and(|(g, _)| g >= op.generation) {
            return Err(io::Error::other("worker settlement conflict"));
        }
        if let Some(duration) = op.crash_ms {
            s.roll(local_day(now()?)?);
            let old = if op.mark.0 == s.day { op.mark.1 } else { 0 };
            let key = format!("{}:{}:{}", op.resource.0, op.resource.1, op.source);
            let credited = s
                .sources
                .get(&key)
                .copied()
                .unwrap_or_default()
                .saturating_sub(old);
            s.provider_ms = s
                .provider_ms
                .saturating_add(duration.saturating_sub(credited));
        }
        s.worker_receipt = Some(id);
        Ok(())
    })
}

pub(crate) struct Account(pub PathBuf, pub String);
fn charge(dir: &Domain, source: &str, ledger: &Ledger, delta: u64) -> Option<u64> {
    let key = format!("{}:{}:{}", dir.id.0, dir.id.1, source);
    transaction(dir, |s| s.record(&key, ledger, now()?, delta)).ok()
}

impl DeviceBudget for Account {
    fn charge_wall(&self, ledger: &Ledger, delta: u64) -> Option<u64> {
        let dir = Domain::open(Directory::open(&self.0).ok()?).ok()?;
        charge(&dir, &self.1, ledger, delta)
    }
    fn wall_used(&self, ledger: &Ledger) -> Option<u64> {
        let dir = Domain::open(Directory::open(&self.0).ok()?).ok()?;
        charge(&dir, &self.1, ledger, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_writes_restart_cancel_and_rollback_do_not_refund() {
        let tmp = kvalah_platform::private_tempdir().unwrap();
        let dir = Directory::open(tmp.path()).unwrap();
        let day = local_day(now().unwrap()).unwrap();
        let account = Account(tmp.path().into(), "prep".into());
        let mut ledger = Ledger {
            day,
            wall_ms: 900,
            ..Ledger::default()
        };
        assert_eq!(account.wall_used(&ledger), Some(900));
        ledger.wall_ms = 1;
        assert_eq!(account.wall_used(&ledger), Some(900));
        begin(&dir, 15).unwrap();
        assert!(begin(&dir, 16).is_err());
        assert!(settle(&dir, 14, Some(20)).is_err());
        settle(&dir, 15, Some(50)).unwrap();
        settle(&dir, 15, Some(50)).unwrap();
        assert!(begin(&dir, 15).is_err());
        drop(dir);
        assert_eq!(
            Account(tmp.path().into(), "worker".into()).wall_used(&ledger),
            Some(951)
        );
        let dir = Directory::open(tmp.path()).unwrap();
        begin(&dir, 16).unwrap();
        drop(dir);
        let dir = Directory::open(tmp.path()).unwrap();
        settle(&dir, 16, None).unwrap();
        assert!(account.wall_used(&ledger).unwrap() > 951);
        transaction(&dir, |s| {
            assert_eq!(s.observe("prep", &ledger, now()? + 86_400_000)?, 0);
            assert_eq!(s.day, day + 1);
            s.provider_ms = 321;
            assert_eq!(s.observe("prep", &ledger, now()?)?, 321);
            Ok(())
        })
        .unwrap();
        dir.replace(FILE, b"broken").unwrap();
        assert_eq!(account.wall_used(&ledger), None);
    }
    #[test]
    fn same_source_deltas_survive_parallel_snapshots_and_restart() {
        use kvalah_governor::{Governor, Moment, Policy};
        let root = kvalah_platform::private_tempdir().unwrap();
        let wall_ms = now().unwrap();
        let day = local_day(wall_ms).unwrap();
        let stale = Ledger {
            day,
            wall_ms: 3_599_940,
            ..Ledger::default()
        };
        let at = Moment {
            wall_ms,
            day,
            minute: 0,
            monotonic_ms: 120,
        };
        let shared = std::sync::Arc::new(Account(root.path().into(), "desktop".into()));
        let mut left = Governor::new(Policy::default(), stale.clone()).unwrap();
        let mut right = Governor::new(Policy::default(), stale.clone()).unwrap();
        left.bind_budget(shared.clone()).unwrap();
        right.bind_budget(shared.clone()).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| left.account(at, 30, 0, 30, 0, None));
            scope.spawn(|| right.account(at, 30, 0, 30, 0, None));
        });
        let reader = Account(root.path().into(), "desktop".into());
        for snapshot in [left.ledger(), right.ledger(), &stale, &Ledger::default()] {
            assert_eq!(reader.wall_used(snapshot), Some(3_600_000));
        }
    }

    #[test]
    fn progress_settlement_exhaustion_and_write_failure() {
        use kvalah_governor::{Governor, Moment, Phase, Policy, Reason, Sensors};
        let root = kvalah_platform::private_tempdir().unwrap();
        let wall_ms = now().unwrap();
        let day = local_day(wall_ms).unwrap();
        let at = Moment {
            wall_ms,
            day,
            minute: 0,
            monotonic_ms: 120,
        };
        let account = std::sync::Arc::new(Account(root.path().into(), "desktop".into()));
        let policy = Policy {
            daily_hours: 1.0,
            ..Policy::default()
        };
        let mut task = Governor::new(
            policy.clone(),
            Ledger {
                day,
                wall_ms: 3_599_880,
                ..Ledger::default()
            },
        )
        .unwrap();
        task.bind_budget(account.clone()).unwrap();
        task.account(at, 70, 70, 0, 0, None);
        task.settle_local_elapsed(at);
        task.settle_local_elapsed(at);
        assert_eq!(task.ledger().wall_ms, 3_600_000);
        assert_eq!(task.ledger().gpu_ms, 70);
        let mut reader = Governor::new(policy, Ledger::default()).unwrap();
        reader.bind_budget(account.clone()).unwrap();
        reader.set_sensors(Sensors {
            on_battery: Some(false),
            ram_available_bytes: Some(64 << 30),
            ram_observed_at: Some(wall_ms),
            ..Sensors::default()
        });
        assert_eq!(
            reader.decide(at, Phase::Preflight, true, None).reason,
            Some(Reason::DailyBudget)
        );
        let dir = Directory::open(root.path()).unwrap();
        let bytes = dir.read(FILE, LIMIT as u64).unwrap().unwrap();
        dir.replace(FILE, b"unreadable").unwrap();
        reader.account(at, 1, 0, 0, 0, None);
        dir.replace(FILE, &bytes).unwrap();
        assert!(reader.budget_fault());
        assert!(!reader.decide(at, Phase::Preflight, true, None).run);
    }

    #[test]
    fn concurrent_sources_and_interrupted_checkpoint() {
        let tmp = kvalah_platform::private_tempdir().unwrap();
        let day = local_day(now().unwrap()).unwrap();
        std::thread::scope(|scope| {
            for id in 0..8 {
                let account = Account(tmp.path().into(), format!("worker-{id}"));
                scope.spawn(move || {
                    account
                        .wall_used(&Ledger {
                            day,
                            wall_ms: 25,
                            ..Ledger::default()
                        })
                        .unwrap();
                });
            }
        });
        let dir = Directory::open(tmp.path()).unwrap();
        let attempt: io::Result<()> = transaction(&dir, |s| {
            s.provider_ms = 999;
            Err(io::Error::other("injected failure"))
        });
        assert!(attempt.is_err());
        assert_eq!(
            Account(tmp.path().into(), "prep".into()).wall_used(&Ledger::default()),
            Some(200)
        );
    }
}

#[test]
fn two_profiles_share_high_water_and_crash_reservation() {
    let root = tempfile::tempdir().unwrap();
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let reopen = |path: &std::path::Path| {
        Domain::bind(
            Directory::open(path).unwrap(),
            Directory::open(root.path()).unwrap(),
        )
        .unwrap()
    };
    let first = reopen(a.path());
    let second = reopen(b.path());
    let snapshot = Ledger {
        day: local_day(now().unwrap()).unwrap(),
        wall_ms: 24,
        ..Ledger::default()
    };
    assert_eq!(charge(&first, "worker", &snapshot, 0), Some(24));
    assert_eq!(charge(&second, "worker", &snapshot, 0), Some(48));
    assert_eq!(charge(&first, "worker", &snapshot, 1), Some(49));
    check_free(&first, 0).unwrap();
    begin(&first, 1).unwrap();
    drop(first);
    let restart = reopen(a.path());
    assert!(check_free(&second, 1).is_err());
    assert!(settle(&restart, 2, Some(4)).is_err());
    settle(&restart, 1, None).unwrap();
    let used = charge(&second, "worker", &snapshot, 0).unwrap();
    assert!(used >= 50);
    drop(restart);
    let restart = reopen(a.path());
    settle(&restart, 1, Some(9999)).unwrap();
    assert_eq!(charge(&restart, "worker", &snapshot, 0), Some(used));
    assert!(check_free(&second, 0).is_err());
    check_free(&second, 1).unwrap();
    restart.remove(FILE).unwrap();
    assert!(check_free(&second, 1).is_err());
    assert_eq!(charge(&restart, "worker", &snapshot, 0), None);
}
