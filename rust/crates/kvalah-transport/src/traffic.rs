//! A shared, bounded egress bucket for large transfer bodies. Control bodies
//! bypass the bucket and keep their own transport slots.
use crate::TransportError;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{Instant, sleep};

const MIN_FRAME: u64 = 1024;
const MAX_FRAME: u64 = 32 * 1024;
const FEEDBACK_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pacing {
    Fixed,
    Adaptive,
}

#[derive(Clone)]
pub struct TrafficController {
    bucket: Arc<Mutex<Bucket>>,
    ceiling: u64,
    mode: Pacing,
}

struct Bucket {
    at: Instant,
    tokens: f64,
    rate: u64,
    reference: Option<Duration>,
    last_feedback: Option<Instant>,
    quiet: u8,
}

impl TrafficController {
    /// A path capacity in bits/s. The data lane can use at most 82% of it.
    pub fn new(bits_per_second: u64, mode: Pacing) -> Result<Self, TransportError> {
        if !(64_000..=10_000_000_000).contains(&bits_per_second) {
            return Err(TransportError::schema());
        }
        let ceiling = bits_per_second / 8 * 82 / 100;
        Ok(Self {
            bucket: Arc::new(Mutex::new(Bucket {
                at: Instant::now(),
                tokens: 0.0,
                rate: ceiling,
                reference: None,
                last_feedback: None,
                quiet: 0,
            })),
            ceiling,
            mode,
        })
    }

    /// Measurements originate from a successful control request on this path.
    /// A single spike can reduce the data rate. Recovery requires a quiet streak.
    pub fn observe_control(&self, rtt: Duration) {
        self.observe_tail(rtt, rtt);
    }

    pub fn observe_tail(&self, reference: Duration, tail: Duration) {
        if self.mode == Pacing::Fixed || reference > tail || tail > Duration::from_secs(15) {
            return;
        }
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        let now = Instant::now();
        if bucket
            .last_feedback
            .is_some_and(|at| now - at < FEEDBACK_INTERVAL)
        {
            return;
        }
        bucket.last_feedback = Some(now);
        let reference = bucket
            .reference
            .map_or(reference, |base| reference.min(base));
        bucket.reference = Some(reference);
        let queued = tail.saturating_sub(reference);
        if queued >= Duration::from_millis(110) {
            bucket.refill(now);
            bucket.rate = (bucket.rate * 3 / 4).max(self.ceiling / 4);
            bucket.quiet = 0;
        } else if queued <= Duration::from_millis(45) {
            bucket.quiet += 1;
            if bucket.quiet == 4 {
                bucket.refill(now);
                bucket.rate = (bucket.rate + self.ceiling / 32).min(self.ceiling);
                bucket.quiet = 0;
            }
        } else {
            bucket.quiet = 0;
        }
    }

    pub fn rate_bytes_s(&self) -> u64 {
        self.bucket.lock().expect("traffic bucket").rate
    }

    pub(crate) fn frame_bytes(&self) -> usize {
        frame_bytes(self.rate_bytes_s()) as usize
    }

    pub(crate) async fn send(&self, bytes: usize) {
        // A frame submitted before a reduction still fits the previous burst.
        // Resetting the future drops the queue entry without charging any tokens.
        let bytes = bytes as f64;
        loop {
            let wait = {
                let mut bucket = self.bucket.lock().expect("traffic bucket");
                bucket.refill(Instant::now());
                let capacity = (frame_bytes(bucket.rate) as f64).max(bytes);
                bucket.tokens = bucket.tokens.min(capacity);
                if bucket.tokens >= bytes {
                    bucket.tokens -= bytes;
                    return;
                }
                Duration::from_secs_f64((bytes - bucket.tokens) / bucket.rate as f64)
            };
            sleep(wait).await;
        }
    }
}

fn frame_bytes(rate: u64) -> u64 {
    (rate / 100).clamp(MIN_FRAME, MAX_FRAME)
}

impl Bucket {
    fn refill(&mut self, now: Instant) {
        // Time without an active sender never creates a burst larger than a frame.
        self.tokens =
            (self.tokens + (now - self.at).as_secs_f64() * self.rate as f64).min(MAX_FRAME as f64);
        self.at = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shared_bucket_reserves_control_and_limits_bursts() {
        let rate = TrafficController::new(1_000_000, Pacing::Fixed).unwrap();
        assert_eq!(rate.rate_bytes_s(), 102_500);
        assert_eq!(rate.frame_bytes(), 1025);
        rate.observe_control(Duration::from_secs(1));
        let started = Instant::now();
        tokio::join!(
            async {
                for _ in 0..4 {
                    rate.send(1024).await;
                }
            },
            async {
                for _ in 0..4 {
                    rate.send(1024).await;
                }
            },
        );
        assert!(started.elapsed() >= Duration::from_millis(70));
    }

    #[tokio::test]
    async fn reduction_is_bounded_and_recovers_only_after_quiet_feedback() {
        let pacing = TrafficController::new(10_000_000, Pacing::Adaptive).unwrap();
        pacing.observe_control(Duration::from_millis(500));
        let ceiling = pacing.rate_bytes_s();
        for ms in [780, 820, 800, 540, 540, 540] {
            pacing.bucket.lock().unwrap().last_feedback = None;
            pacing.observe_control(Duration::from_millis(ms));
        }
        let reduced = pacing.rate_bytes_s();
        assert_eq!(reduced, ceiling * 27 / 64);
        pacing.bucket.lock().unwrap().last_feedback = None;
        pacing.observe_control(Duration::from_millis(540));
        assert_eq!(pacing.rate_bytes_s(), reduced + ceiling / 32);
    }
}
