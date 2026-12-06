use crate::{err, kc2::NONCE_TTL_MS};
use kvalah_core::{DeviceId, ErrorCode, Result, Timestamp};
use std::{collections::HashMap, sync::Mutex};

/// The Coordinator contract uses a globally unique nonce, including across
/// devices. RUST-03 can implement this operation as a single transaction.
pub trait ReplayStore: Send + Sync {
    fn claim(&self, nonce: &str, device: &DeviceId, now: Timestamp) -> Result<()>;
}

/// Bounded isolated test store; do not reuse as persistent Coordinator state.
pub struct IsolatedReplayStore {
    entries: Mutex<Ledger>,
}

#[derive(Default)]
struct Ledger {
    live: HashMap<String, u64>,
    capacity: usize,
    last_sweep: u64,
}
impl Ledger {
    fn insert(&mut self, nonce: &str, now: Timestamp) -> Result<()> {
        // Check the clock only while holding the lock; expire exactly as the
        // SQLite oracle does (strictly less than now, not equal).
        let at = now.get();
        // Once expired claims have been discarded, an earlier wall clock must
        // never create an interval in which those claims become usable again.
        if at < self.last_sweep {
            return Err(err(ErrorCode::ClockSkew));
        }
        if self.live.get(nonce).is_some_and(|expiry| *expiry >= at) {
            return Err(err(ErrorCode::Replay));
        }
        if self.live.len() >= self.capacity {
            let before = self.live.len();
            self.live.retain(|_, until| *until >= at);
            if self.live.len() < before {
                self.last_sweep = at;
            }
            if self.live.len() >= self.capacity {
                return Err(err(ErrorCode::Unavailable));
            }
        }
        let expiry = now.checked_add(Timestamp::try_from(NONCE_TTL_MS)?)?;
        self.live.insert(nonce.to_owned(), expiry.get());
        Ok(())
    }
}
impl IsolatedReplayStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(Ledger {
                capacity,
                ..Ledger::default()
            }),
        }
    }
}
impl ReplayStore for IsolatedReplayStore {
    fn claim(&self, nonce: &str, _device: &DeviceId, now: Timestamp) -> Result<()> {
        if nonce.len() != 32
            || !nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(err(ErrorCode::BadSignature));
        }
        self.entries
            .lock()
            .map_err(|_| err(ErrorCode::Unavailable))?
            .insert(nonce, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loom_single_atomic_nonce_claim() {
        loom::model(|| {
            let state = loom::sync::Arc::new(loom::sync::Mutex::new(Ledger {
                capacity: 1,
                ..Ledger::default()
            }));
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let state = state.clone();
                    loom::thread::spawn(move || {
                        state.lock().unwrap().insert("same", Timestamp::default())
                    })
                })
                .collect();
            let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
            assert_eq!(
                results
                    .iter()
                    .filter_map(|r| r.as_ref().err())
                    .next()
                    .unwrap()
                    .code,
                ErrorCode::Replay
            );
        });
    }
}
