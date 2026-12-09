//! Bounded recovery for authenticated, read-only requests for artifact parts.
use crate::{CancellationToken, Diagnostic, TransportError, lifecycle::retry_delay};
use std::{collections::VecDeque, future::Future, sync::Mutex, time::Duration};
use tokio::time::{Instant, sleep, timeout_at};

pub(crate) const MAX_PART_BYTES: usize = 4 * 1024 * 1024;
const MAX_ATTEMPTS: u8 = 4;
const PART_BUDGET: Duration = Duration::from_secs(120);
const WINDOW: usize = 64;

#[derive(Debug, Default, Clone, Copy)]
pub struct Observation {
    pub rtt_samples: usize,
    pub rtt_p50_ms: Option<u64>,
    pub rtt_p95_ms: Option<u64>,
    pub rtt_p99_ms: Option<u64>,
    pub rtt_history_oldest_age_ms: Option<u64>,
    pub rtt_history_latest_age_ms: Option<u64>,
    pub jitter_p95_ms: Option<u64>,
    pub goodput_bytes_s: Option<u64>,
    pub interrupted_requests: u64,
    pub retried_requests: u64,
    pub successful_parts: u64,
    pub last_recovery_ms: Option<u64>,
}

#[derive(Default)]
struct Samples {
    rtt: VecDeque<(Instant, u64)>,
    rates: VecDeque<(Instant, u64)>,
    stable_parts: u8,
    observation: Observation,
}

#[derive(Default)]
pub struct DataTransfer(Mutex<Samples>);

fn push<T>(window: &mut VecDeque<T>, value: T) {
    if window.len() == WINDOW {
        window.pop_front();
    }
    window.push_back(value);
}

fn percentile(values: impl IntoIterator<Item = u64>, percent: usize) -> Option<u64> {
    let mut values: Vec<_> = values.into_iter().collect();
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(values[(values.len() * percent).div_ceil(100) - 1])
}

fn ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn interrupted(error: &TransportError) -> bool {
    !error.terminal()
        && (matches!(
            error.category,
            Diagnostic::ConnectTimeout
                | Diagnostic::ConnectionReset
                | Diagnostic::ResponseTimeout
                | Diagnostic::DnsError
        ) || (matches!(
            error.category,
            Diagnostic::RateLimited | Diagnostic::QueueFull
        ) && error.code == "RATE_LIMITED")
            || (error.code == "UNAVAILABLE"
                && error.category == Diagnostic::Unavailable
                && (error.http_status.is_none() || matches!(error.http_status, Some(408 | 503)))))
}

fn jitter() -> u16 {
    let mut bytes = [0x80, 0];
    let _ = crate::tls::provider(crate::tls::KeyExchange::Preferred)
        .secure_random
        .fill(&mut bytes);
    u16::from_be_bytes(bytes)
}

impl DataTransfer {
    pub fn reset_path(&self) {
        let mut state = self.0.lock().expect("data metrics");
        state.rtt.clear();
        state.rates.clear();
        state.stable_parts = 0;
        state.observation.last_recovery_ms = None;
    }

    pub fn observe_rtt(&self, duration: Duration) {
        push(
            &mut self.0.lock().expect("data metrics").rtt,
            (Instant::now(), ms(duration)),
        );
    }

    pub fn observation(&self) -> Observation {
        let state = self.0.lock().expect("data metrics");
        let rtt = &state.rtt;
        let values = || rtt.iter().map(|(_, value)| *value);
        let now = Instant::now();
        Observation {
            rtt_samples: rtt.len(),
            rtt_p50_ms: percentile(values(), 50),
            rtt_p95_ms: percentile(values(), 95),
            rtt_p99_ms: percentile(values(), 99),
            rtt_history_oldest_age_ms: rtt.front().map(|(at, _)| ms(now - *at)),
            rtt_history_latest_age_ms: rtt.back().map(|(at, _)| ms(now - *at)),
            jitter_p95_ms: percentile(
                values().zip(values().skip(1)).map(|(a, b)| a.abs_diff(b)),
                95,
            ),
            goodput_bytes_s: percentile(state.rates.iter().map(|(_, rate)| *rate), 50),
            ..state.observation
        }
    }

    pub fn commit_group(&self) -> usize {
        let state = self.0.lock().expect("data metrics");
        if state.stable_parts >= 4
            && percentile(state.rates.iter().map(|(_, rate)| *rate), 50)
                .is_some_and(|v| v >= 10 * 1024 * 1024)
            && percentile(state.rtt.iter().map(|(_, ms)| *ms), 95).is_some_and(|v| v < 150)
        {
            4
        } else {
            1
        }
    }

    pub fn conservative_goodput(&self) -> Option<u64> {
        let state = self.0.lock().expect("data metrics");
        let now = Instant::now();
        let fresh = |sample: &&(Instant, u64)| now - sample.0 <= Duration::from_secs(60);
        if state.rates.iter().filter(fresh).count() < 3 {
            return None;
        }
        percentile(state.rates.iter().filter(fresh).map(|(_, rate)| *rate), 25)
    }

    fn read_timeout(&self, bytes: usize, attempt: u8) -> Duration {
        let state = self.0.lock().expect("data metrics");
        let rate = percentile(state.rates.iter().map(|(_, rate)| *rate), 25)
            .unwrap_or(128 * 1024)
            .max(1);
        let rtt = percentile(state.rtt.iter().map(|(_, ms)| *ms), 95).unwrap_or(1_000);
        let estimate =
            ((bytes as u64 * 2_000).div_ceil(rate)).saturating_add(rtt.saturating_mul(4));
        let backed_off = estimate.saturating_mul(1 << (attempt - 1));
        // An isolated fast part on a long or unmeasured path is insufficient
        // evidence to shorten the original 30-second read allowance.
        let floor = if rtt < 150 && state.stable_parts >= 4 {
            8_000
        } else {
            30_000
        };
        Duration::from_millis(backed_off.clamp(floor, 90_000))
    }

    /// The caller signs and authorizes each invocation and verifies the digest.
    /// Recovery is only suitable for read-only, immutable parts.
    pub async fn read<T, F, Ahead>(
        &self,
        bytes: usize,
        authority_budget: Duration,
        cancel: &CancellationToken,
        mut fetch: F,
    ) -> Result<T, TransportError>
    where
        F: FnMut(Duration) -> Ahead,
        Ahead: Future<Output = Result<T, TransportError>>,
    {
        self.read_with_deadline(bytes, authority_budget, cancel, |idle, _| fetch(idle))
            .await
    }

    /// Every attempt shares this monotonic deadline, including its admission
    /// and accounting. A refresh may replace the grant within this budget.
    pub async fn read_with_deadline<T, F, Ahead>(
        &self,
        bytes: usize,
        authority_budget: Duration,
        cancel: &CancellationToken,
        fetch: F,
    ) -> Result<T, TransportError>
    where
        F: FnMut(Duration, Instant) -> Ahead,
        Ahead: Future<Output = Result<T, TransportError>>,
    {
        self.read_attempts(bytes, authority_budget, cancel, fetch, false)
            .await
    }

    /// The provider enforces the deadline and cancellation on I/O itself.
    /// Join each attempt so durable ownership is released before retry backoff.
    pub async fn read_owned_attempt<T, F, Ahead>(
        &self,
        bytes: usize,
        authority_budget: Duration,
        cancel: &CancellationToken,
        fetch: F,
    ) -> Result<T, TransportError>
    where
        F: FnMut(Duration, Instant) -> Ahead,
        Ahead: Future<Output = Result<T, TransportError>>,
    {
        self.read_attempts(bytes, authority_budget, cancel, fetch, true)
            .await
    }

    async fn read_attempts<T, F, Ahead>(
        &self,
        bytes: usize,
        authority_budget: Duration,
        cancel: &CancellationToken,
        mut fetch: F,
        joined: bool,
    ) -> Result<T, TransportError>
    where
        F: FnMut(Duration, Instant) -> Ahead,
        Ahead: Future<Output = Result<T, TransportError>>,
    {
        if !(1..=MAX_PART_BYTES).contains(&bytes) {
            return Err(TransportError::local(Diagnostic::Limit));
        }
        let deadline = Instant::now() + authority_budget.min(PART_BUDGET);
        let mut first_failure = None;
        for attempt in 1..=MAX_ATTEMPTS {
            let started = Instant::now();
            if cancel.is_cancelled() {
                return Err(TransportError::local(Diagnostic::Cancelled));
            }
            if started >= deadline {
                return Err(TransportError::local(Diagnostic::ResponseTimeout));
            }
            if attempt > 1 {
                let mut state = self.0.lock().expect("data metrics");
                state.observation.retried_requests += 1;
            }
            let timeout = self.read_timeout(bytes, attempt);
            let result = if joined {
                fetch(timeout, deadline).await
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(TransportError::local(Diagnostic::Cancelled)),
                    result = timeout_at(deadline, async { fetch(timeout, deadline).await }) =>
                        result.unwrap_or_else(|_| Err(TransportError::local(Diagnostic::ResponseTimeout))),
                }
            };
            match result {
                Ok(value) => {
                    let mut state = self.0.lock().expect("data metrics");
                    let micros = u64::try_from(started.elapsed().as_micros())
                        .unwrap_or(u64::MAX)
                        .max(1);
                    push(
                        &mut state.rates,
                        (Instant::now(), bytes as u64 * 1_000_000 / micros),
                    );
                    state.observation.successful_parts += 1;
                    state.stable_parts = state.stable_parts.saturating_add(1);
                    if let Some(at) = first_failure {
                        state.observation.last_recovery_ms = Some(ms(Instant::now() - at));
                    }
                    return Ok(value);
                }
                Err(error) if interrupted(&error) => {
                    let failed_at = Instant::now();
                    first_failure.get_or_insert(failed_at);
                    {
                        let mut state = self.0.lock().expect("data metrics");
                        state.stable_parts = 0;
                        state.observation.interrupted_requests += 1;
                    }
                    let delay = retry_delay(attempt, jitter(), error.retry_after);
                    if attempt == MAX_ATTEMPTS
                        || delay >= deadline.saturating_duration_since(failed_at)
                    {
                        return Err(error);
                    }
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(TransportError::local(Diagnostic::Cancelled)),
                        _ = sleep(delay) => {}
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(TransportError::local(Diagnostic::Unavailable))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(start_paused = true)]
    async fn the_second_attempt_cannot_reuse_the_first_attempts_read_budget() {
        let transfer = DataTransfer::default();
        let started = Instant::now();
        let attempts = AtomicUsize::new(0);
        let space = std::sync::Mutex::new(Vec::new());
        let error = transfer
            .read_with_deadline(
                1 << 20,
                Duration::from_secs(150),
                &CancellationToken::new(),
                |_, end| {
                    let attempt = attempts.fetch_add(1, Ordering::Relaxed);
                    space
                        .lock()
                        .unwrap()
                        .push(end.saturating_duration_since(Instant::now()));
                    async move {
                        if attempt == 0 {
                            sleep(Duration::from_secs(90)).await;
                            Err::<(), _>(
                                TransportError::local(Diagnostic::ResponseTimeout)
                                    .during(crate::Phase::Body),
                            )
                        } else {
                            std::future::pending().await
                        }
                    }
                },
            )
            .await
            .unwrap_err();
        let budgets = space.into_inner().unwrap();
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        assert_eq!(budgets[0], PART_BUDGET);
        assert!(budgets[1] < Duration::from_secs(30));
        assert_eq!(started.elapsed(), PART_BUDGET);
        assert_eq!(error.category, Diagnostic::ResponseTimeout);
    }

    #[tokio::test]
    async fn certificate_and_lease_failures_are_terminal_for_a_part() {
        for expected in [
            TransportError::local(Diagnostic::PinMismatch),
            TransportError::new(Diagnostic::Unknown, "LEASE_EXPIRED"),
            TransportError::new(Diagnostic::Unknown, "HASH_MISMATCH"),
            TransportError::new(Diagnostic::Unknown, "TRAFFIC_CAP"),
        ] {
            let profile = DataTransfer::default();
            let count = AtomicUsize::new(0);
            let error = profile
                .read(1024, PART_BUDGET, &CancellationToken::new(), |_| {
                    count.fetch_add(1, Ordering::Relaxed);
                    std::future::ready(Err::<(), _>(expected.clone()))
                })
                .await
                .unwrap_err();
            assert_eq!(error, expected);
            assert_eq!(count.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn retry_after_never_extends_authority_and_cancel_interrupts_backoff() {
        let profile = DataTransfer::default();
        let count = AtomicUsize::new(0);
        let error = profile
            .read(
                1024,
                Duration::from_millis(200),
                &CancellationToken::new(),
                |_| {
                    count.fetch_add(1, Ordering::Relaxed);
                    let mut error = TransportError::local(Diagnostic::RateLimited);
                    error.retry_after = Some(Duration::from_secs(50));
                    std::future::ready(Err::<(), _>(error))
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.category, Diagnostic::RateLimited);
        assert_eq!(count.load(Ordering::Relaxed), 1);

        let stop = CancellationToken::new();
        let at = Instant::now();
        let (read, ()) = tokio::join!(
            profile.read(1024, PART_BUDGET, &stop, |_| {
                std::future::ready(Err::<(), _>(TransportError::local(
                    Diagnostic::ConnectionReset,
                )))
            }),
            async {
                sleep(Duration::from_millis(20)).await;
                stop.cancel();
            },
        );
        assert_eq!(read.unwrap_err().category, Diagnostic::Cancelled);
        assert!(at.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn link_samples_and_commit_window_reset_on_reconnection() {
        let profile = DataTransfer::default();
        for ms in [1, 2, 4, 5, 8] {
            profile.observe_rtt(Duration::from_millis(ms));
        }
        for _ in 0..4 {
            profile
                .read(
                    MAX_PART_BYTES,
                    PART_BUDGET,
                    &CancellationToken::new(),
                    |read| {
                        assert!((Duration::from_secs(8)..=Duration::from_secs(90)).contains(&read));
                        std::future::ready(Ok(()))
                    },
                )
                .await
                .unwrap();
        }
        assert_eq!(profile.commit_group(), 4);
        assert_eq!(profile.observation().rtt_p95_ms, Some(8));
        assert_eq!(profile.observation().jitter_p95_ms, Some(3));
        profile.reset_path();
        assert_eq!(profile.commit_group(), 1);
        assert_eq!(profile.observation().goodput_bytes_s, None);
        assert_eq!(profile.observation().successful_parts, 4);
    }

    #[test]
    fn a_fast_part_cannot_shorten_the_read_floor_on_a_high_rtt_link() {
        let profile = DataTransfer::default();
        profile.observe_rtt(Duration::from_millis(1_000));
        let mut state = profile.0.lock().unwrap();
        state.rates.push_back((Instant::now(), 64 * 1024 * 1024));
        state.stable_parts = 5;
        drop(state);
        assert_eq!(
            profile.read_timeout(1024 * 1024, 1),
            Duration::from_secs(30)
        );
        assert!(profile.read_timeout(MAX_PART_BYTES, 4) <= Duration::from_secs(90));
    }
}
