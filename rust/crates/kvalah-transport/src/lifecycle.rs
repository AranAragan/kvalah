use crate::{CancellationToken, Diagnostic, TransportError};
use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Connecting,
    Connected,
    Degraded,
    Reconnecting,
    Disconnected,
    Cancelled,
    Terminated,
}

impl State {
    /// State of an idle worker. Active task and Governor state belong to the Worker.
    pub fn worker_state(self) -> &'static str {
        match self {
            Self::Connecting => "CONNECTING",
            Self::Connected => "IDLE",
            Self::Degraded | Self::Terminated | Self::Reconnecting => "ERROR_RECOVERABLE",
            Self::Cancelled | Self::Disconnected => "STOPPED",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub state: State,
    pub attempts: u8,
    pub next_retry_ms: Option<u64>,
    pub last_error: Option<TransportError>,
}
impl Snapshot {
    fn transition(&mut self, next: Self) {
        if !matches!(self.state, State::Cancelled | State::Terminated) {
            *self = next;
        }
    }
}

struct Guard<'a>(&'a AtomicBool);
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// An instance owns at most one asynchronous reconnect transaction. The caller's
/// attempt future must drop in-flight I/O on cancellation; the HTTPS client does.
pub struct Connection {
    running: AtomicBool,
    snapshot: Mutex<Snapshot>,
    cancel: CancellationToken,
    max_attempts: u8,
}
impl Connection {
    pub fn new(max_attempts: u8) -> Arc<Self> {
        Arc::new(Self {
            running: AtomicBool::new(false),
            max_attempts: max_attempts.max(1),
            cancel: CancellationToken::new(),
            snapshot: Mutex::new(Snapshot {
                state: State::Disconnected,
                attempts: 0,
                next_retry_ms: None,
                last_error: None,
            }),
        })
    }
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.lock().expect("state lock").clone()
    }
    pub fn cancel(&self) {
        self.cancel.cancel();
        self.set(State::Cancelled, 0, None, None);
    }
    fn set(&self, state: State, n: u8, due: Option<u64>, err: Option<TransportError>) {
        let mut s = self.snapshot.lock().expect("state lock");
        s.transition(Snapshot {
            state,
            attempts: n,
            next_retry_ms: due,
            last_error: err,
        });
    }
    pub async fn recover<F, A>(
        &self,
        mut attempt: F,
        clock_ms: impl Fn() -> u64,
        mut jitter: impl FnMut() -> u16,
    ) -> Result<(), TransportError>
    where
        F: FnMut(bool) -> A,
        A: Future<Output = Result<(), TransportError>>,
    {
        self.running
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| TransportError::local(Diagnostic::QueueFull))?;
        let _guard = Guard(&self.running);
        let prior = self.snapshot();
        if prior.state == State::Terminated {
            return Err(prior
                .last_error
                .unwrap_or_else(|| TransportError::local(Diagnostic::Unavailable)));
        }
        let mut new_session = false;
        for n in 1..=self.max_attempts {
            self.set(
                if n == 1 {
                    State::Connecting
                } else {
                    State::Reconnecting
                },
                n,
                None,
                None,
            );
            let result = tokio::select! { biased; _=self.cancel.cancelled()=>return Err(TransportError::local(Diagnostic::Cancelled)), r=async {attempt(new_session).await}=>r };
            match result {
                Ok(()) => {
                    self.set(State::Connected, n, None, None);
                    return Ok(());
                }
                Err(e) if e.terminal() => {
                    self.set(State::Terminated, n, None, Some(e.clone()));
                    return Err(e);
                }
                Err(e) if e.category == Diagnostic::Cancelled => {
                    self.cancel();
                    return Err(e);
                }
                Err(e) if n == self.max_attempts || !retryable(&e) => {
                    self.set(State::Disconnected, n, None, Some(e.clone()));
                    return Err(e);
                }
                Err(e) => {
                    // Ask the next attempt to discard the unrecognised session
                    // exactly once. The session owner tracks any acquired replacement.
                    new_session = e.code == "SESSION_REQUIRED";
                    let wait = retry_delay(n, jitter(), e.retry_after);
                    self.set(
                        State::Degraded,
                        n,
                        Some(clock_ms().saturating_add(wait.as_millis() as u64)),
                        Some(e),
                    );
                    tokio::select! { biased; _=self.cancel.cancelled()=>return Err(TransportError::local(Diagnostic::Cancelled)), _=tokio::time::sleep(wait)=>{} }
                }
            }
        }
        Err(TransportError::local(Diagnostic::Unavailable))
    }
}
fn retryable(e: &TransportError) -> bool {
    matches!(
        e.category,
        Diagnostic::DnsError
            | Diagnostic::ConnectTimeout
            | Diagnostic::TlsError
            | Diagnostic::ResponseTimeout
            | Diagnostic::ConnectionReset
            | Diagnostic::RateLimited
            | Diagnostic::Unavailable
            | Diagnostic::SessionRequired
    ) || matches!(e.code.as_str(), "CLOCK_SKEW" | "REPLAY")
        || matches!(e.http_status, Some(500 | 503))
}
pub fn retry_delay(failure: u8, sample: u16, retry_after: Option<Duration>) -> Duration {
    let base = if failure > 5 {
        60_000
    } else {
        let scale = 0.8 + 0.4 * f64::from(sample) / f64::from(u16::MAX);
        ((2000_u64 << failure.max(1).saturating_sub(1)) as f64 * scale)
            .round()
            .min(30_000.0) as u64
    };
    Duration::from_millis(base).max(retry_after.unwrap_or_default().min(Duration::from_secs(60)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn loom_late_success_cannot_revive_superseded_or_cancelled_connection() {
        loom::model(|| {
            use loom::{
                sync::{Arc, Mutex},
                thread,
            };
            let initial = Snapshot {
                state: State::Reconnecting,
                attempts: 2,
                next_retry_ms: None,
                last_error: None,
            };
            let shared = Arc::new(Mutex::new(initial.clone()));
            let mut jobs = Vec::new();
            for next in [State::Connected, State::Terminated, State::Cancelled] {
                let data = shared.clone();
                let update = Snapshot {
                    state: next,
                    ..initial.clone()
                };
                jobs.push(thread::spawn(move || {
                    data.lock().unwrap().transition(update)
                }));
            }
            for job in jobs {
                job.join().unwrap();
            }
            assert!(matches!(
                shared.lock().unwrap().state,
                State::Terminated | State::Cancelled
            ));
        });
    }
    #[test]
    fn bounded_retry_matches_node() {
        assert_eq!(retry_delay(1, 0, None).as_millis(), 1600);
        assert_eq!(retry_delay(1, u16::MAX, None).as_millis(), 2400);
        assert_eq!(retry_delay(5, u16::MAX, None).as_secs(), 30);
        assert_eq!(retry_delay(255, 0, Some(Duration::MAX)).as_secs(), 60);
    }
    #[tokio::test]
    async fn superseded_is_terminal_until_new_connection() {
        let conn = Connection::new(10);
        let first = conn
            .recover(
                |_| async { Err(TransportError::local(Diagnostic::SessionSuperseded)) },
                || 0,
                || 0,
            )
            .await;
        assert_eq!(first.unwrap_err().code, "SESSION_SUPERSEDED");
        assert_eq!(conn.snapshot().state, State::Terminated);
        let next = conn
            .recover(
                |_| async { panic!("superseded session retried") },
                || 0,
                || 0,
            )
            .await;
        assert_eq!(next.unwrap_err().category, Diagnostic::SessionSuperseded);
    }
    #[tokio::test]
    async fn missing_session_renews_identity_once() {
        let conn = Connection::new(4);
        let mut seen = Vec::new();
        conn.recover(
            |new| {
                seen.push(new);
                std::future::ready(match seen.len() {
                    1 => Err(TransportError::local(Diagnostic::SessionRequired)),
                    2 => Err(TransportError::local(Diagnostic::Unavailable)),
                    _ => Ok(()),
                })
            },
            || 0,
            || 0,
        )
        .await
        .unwrap();
        assert_eq!(seen, [false, true, false]);
        assert_eq!(conn.snapshot().state, State::Connected);
    }
    #[tokio::test]
    async fn one_recovery_and_shutdown_cancel_wait() {
        let conn = Connection::new(4);
        let task = conn.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut tx = Some(tx);
        let work = tokio::spawn(async move {
            task.recover(
                |_| {
                    tx.take().unwrap().send(()).unwrap();
                    std::future::ready(Err(TransportError::local(Diagnostic::Unavailable)))
                },
                || 25,
                || 0,
            )
            .await
        });
        rx.await.unwrap();
        assert_eq!(conn.snapshot().next_retry_ms, Some(1625));
        assert_eq!(
            conn.recover(|_| async { Ok(()) }, || 0, || 0)
                .await
                .unwrap_err()
                .category,
            Diagnostic::QueueFull
        );
        conn.cancel();
        assert_eq!(
            work.await.unwrap().unwrap_err().category,
            Diagnostic::Cancelled
        );
        assert_eq!(conn.snapshot().state, State::Cancelled);
    }
}
