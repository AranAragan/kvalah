//! Desktop accounting checkpoint, serialized separately from the resource
//! lock so a running owner can still observe budget changes. No allocator.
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
const DAY: u64 = 86_400_000;

fn now() -> io::Result<u64> {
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
}

fn transaction<T>(dir: &Directory, f: impl FnOnce(&mut State) -> io::Result<T>) -> io::Result<T> {
    let lock = dir
        .lock_file(".compute-budget-lock")
        .map_err(io::Error::other)?;
    lock.lock()?;
    let mut state: State = match dir.read(FILE, LIMIT as u64).map_err(io::Error::other)? {
        Some(bytes) => serde_json::from_slice(&bytes)?,
        None => State::default(),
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
    fn observe(&mut self, key: &str, ledger: &Ledger, at: u64) -> io::Result<u64> {
        self.roll((at / DAY) as u32);
        if ledger.day > self.day {
            return Err(io::Error::other("future ledger"));
        }
        if ledger.day == self.day && ledger.wall_ms != 0 {
            let wall = self.sources.entry(key.into()).or_default();
            *wall = (*wall).max(ledger.wall_ms);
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
            self.roll((at / DAY) as u32);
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

pub(crate) struct Account(pub PathBuf, pub String);
impl DeviceBudget for Account {
    fn wall_used(&self, ledger: &Ledger) -> Option<u64> {
        let dir = Directory::open(&self.0).ok()?;
        transaction(&dir, |s| s.observe(&self.1, ledger, now()?)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_writes_restart_cancel_and_rollback_do_not_refund() {
        let tmp = kvalah_platform::private_tempdir().unwrap();
        let dir = Directory::open(tmp.path()).unwrap();
        let day = (now().unwrap() / DAY) as u32;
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
            assert_eq!(s.observe("prep", &ledger, (day as u64 + 1) * DAY)?, 0);
            assert_eq!(s.day, day + 1);
            s.provider_ms = 321;
            assert_eq!(s.observe("prep", &ledger, day as u64 * DAY)?, 321);
            Ok(())
        })
        .unwrap();
        dir.replace(FILE, b"broken").unwrap();
        assert_eq!(account.wall_used(&ledger), None);
    }
    #[test]
    fn concurrent_sources_and_interrupted_checkpoint() {
        let tmp = kvalah_platform::private_tempdir().unwrap();
        let day = (now().unwrap() / DAY) as u32;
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
