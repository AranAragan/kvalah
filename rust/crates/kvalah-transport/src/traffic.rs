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
const AUTOMATIC_BURST_LIMIT: u64 = 4096;
const FEEDBACK_INTERVAL: Duration = Duration::from_millis(250);
const INITIAL_RATE: u64 = 80_000;
const MIN_RATE: u64 = 56_000;
pub const AUTOMATIC_START_PART_BYTES: u64 = 512 << 10;
const MAX_AUTO_RATE: u64 = 25_000_000;
const FRESH: Duration = Duration::from_secs(3);

pub(crate) fn upload_body_budget(bytes: usize, registered_part: bool) -> Duration {
    // Older Fusion outboxes can already be bound to a 4 MiB part. At the
    // automatic floor the body alone needs about 75 seconds for that size.
    let max = if registered_part {
        (crate::adaptive::MAX_PART_BYTES as u64).div_ceil(MIN_RATE) + 8
    } else {
        60
    };
    Duration::from_secs(((bytes as u64).div_ceil(MIN_RATE) + 8).clamp(30, max))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pacing {
    Fixed,
    Adaptive,
    Automatic,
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
    preflight_at: Instant,
    deliveries: Vec<Delivery>,
    references: Vec<PathRtt>,
    released: u64,
    reported: u64,
    rate_reason: &'static str,
}

struct Delivery {
    source: String,
    at: Instant,
    rate: u64,
}

struct PathRtt {
    source: String,
    at: Instant,
    minimum: Duration,
}

impl TrafficController {
    /// A path capacity in bits/s. The data lane can use at most 82% of it.
    pub fn new(bits_per_second: u64, mode: Pacing) -> Result<Self, TransportError> {
        if !(64_000..=10_000_000_000).contains(&bits_per_second) {
            return Err(TransportError::schema());
        }
        let ceiling = bits_per_second / 8 * 82 / 100;
        Ok(Self::with_rates(ceiling, ceiling, mode))
    }

    pub fn automatic() -> Self {
        Self::with_rates(INITIAL_RATE, MAX_AUTO_RATE, Pacing::Automatic)
    }

    fn with_rates(rate: u64, ceiling: u64, mode: Pacing) -> Self {
        let now = Instant::now();
        Self {
            bucket: Arc::new(Mutex::new(Bucket {
                at: now,
                tokens: 0.0,
                rate,
                reference: None,
                last_feedback: None,
                quiet: 0,
                preflight_at: now,
                deliveries: Vec::new(),
                references: Vec::new(),
                released: 0,
                reported: 0,
                rate_reason: "initial",
            })),
            ceiling,
            mode,
        }
    }

    pub fn is_automatic(&self) -> bool {
        self.mode == Pacing::Automatic
    }

    pub(crate) fn reset(&self) {
        if self.is_automatic() {
            let mut bucket = self.bucket.lock().expect("traffic bucket");
            let now = Instant::now();
            bucket.rate = INITIAL_RATE;
            bucket.tokens = 0.0;
            bucket.at = now;
            bucket.last_feedback = None;
            bucket.reference = None;
            bucket.deliveries.clear();
            bucket.references.clear();
            bucket.reported = bucket.released;
            bucket.quiet = 0;
            bucket.preflight_at = now;
            bucket.rate_reason = "path_reset";
        }
    }

    /// Count received application bytes in a bounded observation interval.
    /// A sample can support a small probe increase. It is never a rate command.
    pub fn observe_delivery(&self, bytes: u64, interval: Duration) {
        self.observe_delivery_from("", bytes, interval);
    }

    pub fn observe_delivery_from(&self, source: &str, bytes: u64, interval: Duration) {
        self.delivery(source, bytes, interval, Duration::from_millis(2500));
    }

    pub(crate) fn observe_upload_ack(&self, bytes: u64, interval: Duration) {
        self.delivery("", bytes, interval, Duration::from_secs(120));
    }

    fn delivery(&self, source: &str, bytes: u64, interval: Duration, limit: Duration) {
        if !self.is_automatic()
            || !(Duration::from_millis(150)..=limit).contains(&interval)
            || bytes > 64 * 1024 * 1024
            || source.len() > 128
        {
            return;
        }
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        let now = Instant::now();
        bucket.deliveries.retain(|entry| now - entry.at <= FRESH);
        let unreported = bucket.released.saturating_sub(bucket.reported);
        let credited = bytes.min(unreported);
        bucket.reported += credited;
        let rate = (u128::from(credited) * 1000 / interval.as_millis()) as u64;
        if let Some(entry) = bucket
            .deliveries
            .iter_mut()
            .find(|entry| entry.source == source)
        {
            entry.at = now;
            entry.rate = rate;
        } else if bucket.deliveries.len() < 16 {
            bucket.deliveries.push(Delivery {
                source: source.to_owned(),
                at: now,
                rate,
            });
        }
    }

    /// Measurements originate from a successful control request on this path.
    /// A single spike can reduce the data rate. Recovery requires a quiet streak.
    pub fn observe_control(&self, rtt: Duration) {
        self.observe_control_from("", rtt);
    }

    pub fn observe_control_from(&self, source: &str, rtt: Duration) {
        self.observe_path(source, rtt, rtt);
    }

    pub fn observe_tail(&self, reference: Duration, tail: Duration) {
        self.observe_tail_from("", reference, tail);
    }

    pub fn observe_tail_from(&self, source: &str, reference: Duration, tail: Duration) {
        self.observe_path(source, reference, tail);
    }

    fn observe_path(&self, source: &str, reference: Duration, tail: Duration) {
        if self.mode == Pacing::Fixed
            || source.len() > 128
            || reference > tail
            || tail > Duration::from_secs(15)
        {
            return;
        }
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        let now = Instant::now();
        let queue = if self.is_automatic() {
            bucket.expire_observations(now);
            let Some(base) = bucket.path_minimum(source, reference, now) else {
                return;
            };
            tail.saturating_sub(base)
        } else {
            Duration::ZERO
        };
        if bucket
            .last_feedback
            .is_some_and(|at| now - at < FEEDBACK_INTERVAL)
        {
            return;
        }
        if self.is_automatic() {
            bucket.observe_automatic(now, queue, self.ceiling);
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
            bucket.rate_reason = "control_queue";
            bucket.quiet = 0;
        } else if queued <= Duration::from_millis(45) {
            bucket.quiet += 1;
            if bucket.quiet == 4 {
                bucket.refill(now);
                bucket.rate = (bucket.rate + self.ceiling / 32).min(self.ceiling);
                bucket.rate_reason = "quiet_control";
                bucket.quiet = 0;
            }
        } else {
            bucket.quiet = 0;
        }
    }

    pub fn rate_bytes_s(&self) -> u64 {
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        if self.is_automatic() {
            bucket.expire_observations(Instant::now());
        }
        bucket.rate
    }

    pub fn observation(&self) -> (u64, u64, &'static str) {
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        if self.is_automatic() {
            bucket.expire_observations(Instant::now());
        }
        (bucket.rate, bucket.released, bucket.rate_reason)
    }

    pub(crate) fn frame_bytes(&self) -> usize {
        self.frame_for(self.rate_bytes_s()) as usize
    }

    fn frame_for(&self, rate: u64) -> u64 {
        if self.is_automatic() {
            frame_bytes(rate).min(AUTOMATIC_BURST_LIMIT)
        } else {
            frame_bytes(rate)
        }
    }

    fn burst_for(&self, rate: u64) -> u64 {
        let frame = self.frame_for(rate);
        if self.is_automatic() {
            // Preserve late timer credit across consecutive frames without
            // exceeding the automatic mode's existing burst limit.
            (frame * 2).min(AUTOMATIC_BURST_LIMIT)
        } else {
            frame
        }
    }

    pub(crate) async fn send(&self, bytes: usize) {
        // A frame submitted before a reduction still fits the previous burst.
        // Resetting the future drops the queue entry without charging any tokens.
        let charge = bytes as u64;
        let bytes = charge as f64;
        loop {
            let wait = {
                let mut bucket = self.bucket.lock().expect("traffic bucket");
                let now = Instant::now();
                if self.is_automatic() {
                    bucket.expire_observations(now);
                }
                bucket.refill(now);
                let capacity = (self.burst_for(bucket.rate) as f64).max(bytes);
                bucket.tokens = bucket.tokens.min(capacity);
                if bucket.tokens >= bytes {
                    bucket.tokens -= bytes;
                    bucket.released = bucket.released.saturating_add(charge);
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
    fn expire_observations(&mut self, now: Instant) {
        if self.last_feedback.is_some_and(|at| now - at > FRESH) {
            self.rate = self.rate.min(INITIAL_RATE);
            self.rate_reason = "feedback_expired";
            self.reference = None;
            self.deliveries.clear();
            self.references.clear();
            self.reported = self.released;
            self.last_feedback = None;
            self.quiet = 0;
            self.tokens = 0.0;
            self.at = now;
        }
    }

    fn path_minimum(&mut self, source: &str, rtt: Duration, now: Instant) -> Option<Duration> {
        self.references.retain(|path| now - path.at <= FRESH);
        if let Some(path) = self
            .references
            .iter_mut()
            .find(|path| path.source == source)
        {
            path.at = now;
            path.minimum = path.minimum.min(rtt);
            return Some(path.minimum);
        }
        if self.references.len() >= 16 {
            return None;
        }
        self.references.push(PathRtt {
            source: source.to_owned(),
            at: now,
            minimum: rtt,
        });
        Some(rtt)
    }

    fn observe_automatic(&mut self, now: Instant, queue: Duration, cap: u64) {
        self.deliveries.retain(|entry| now - entry.at <= FRESH);
        self.last_feedback = Some(now);
        let observed = self
            .deliveries
            .iter()
            .map(|entry| entry.rate)
            .reduce(u64::saturating_add);
        if queue >= Duration::from_millis(65) {
            self.refill(now);
            let lower = observed.map_or(self.rate / 2, |value| self.rate.min(value) * 3 / 4);
            self.rate = lower.min(self.rate / 2).max(MIN_RATE);
            self.rate_reason = "control_queue";
            self.quiet = 0;
        } else if queue <= Duration::from_millis(30)
            && observed.is_some_and(|rate| rate >= self.rate * 3 / 4)
        {
            self.quiet += 1;
            if self.quiet >= 3 && now - self.preflight_at >= Duration::from_millis(1500) {
                self.refill(now);
                self.rate = (self.rate + self.rate / 8).min(cap);
                self.rate_reason = "quiet_control_and_goodput";
                self.quiet = 0;
            }
        } else {
            self.quiet = 0;
        }
    }

    fn refill(&mut self, now: Instant) {
        // send applies the pacing mode's burst cap before releasing bytes.
        self.tokens =
            (self.tokens + (now - self.at).as_secs_f64() * self.rate as f64).min(MAX_FRAME as f64);
        self.at = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "wall clock diagnostic for the local timer scheduler"]
    async fn measure_automatic_frame_pacing() {
        for setting in [56_000, 80_000, 160_000] {
            let controller =
                TrafficController::with_rates(setting, MAX_AUTO_RATE, Pacing::Automatic);
            let frame = controller.frame_bytes();
            let start = Instant::now();
            let count = 128;
            for _ in 0..count {
                controller.send(frame).await;
            }
            let elapsed = start.elapsed().as_secs_f64();
            println!(
                "configured_bps={setting} frame_bytes={frame} frames={count} elapsed_s={elapsed:.6} useful_bps={:.1}",
                (frame * count) as f64 / elapsed
            );
        }
    }

    #[test]
    fn two_paths_keep_separate_rtt_baselines_in_one_shared_bucket() {
        let pacer = TrafficController::automatic();
        let pulse = |source, ms| {
            pacer.bucket.lock().unwrap().last_feedback = None;
            pacer.observe_control_from(source, Duration::from_millis(ms));
        };
        for _ in 0..3 {
            pulse("near", 12);
            pulse("far", 420);
        }
        assert_eq!(pacer.rate_bytes_s(), INITIAL_RATE);
        pulse("far", 492);
        assert_eq!(pacer.rate_bytes_s(), MIN_RATE);
        assert_eq!(pacer.bucket.lock().unwrap().references.len(), 2);
    }

    #[tokio::test]
    async fn automatic_rate_counts_sent_bytes_once_and_expires_stale_feedback() {
        let rate = TrafficController::automatic();
        let sample = |rtt| {
            rate.bucket.lock().unwrap().last_feedback = None;
            rate.observe_control(Duration::from_millis(rtt));
        };
        rate.bucket.lock().unwrap().preflight_at = Instant::now() - Duration::from_secs(2);
        for _ in 0..4 {
            rate.observe_delivery_from("worker-a", 4 << 20, Duration::from_millis(500));
            sample(8);
        }
        assert_eq!(rate.rate_bytes_s(), INITIAL_RATE);
        let mut state = rate.bucket.lock().unwrap();
        state.released = 80_000;
        drop(state);
        rate.observe_delivery_from("worker-a", 38_000, Duration::from_secs(1));
        rate.observe_delivery_from("worker-b", 42_000, Duration::from_secs(1));
        for _ in 0..3 {
            sample(8);
        }
        assert!(rate.rate_bytes_s() > INITIAL_RATE);
        sample(120);
        assert_eq!(rate.rate_bytes_s(), MIN_RATE);
        {
            let mut state = rate.bucket.lock().unwrap();
            state.last_feedback = Some(Instant::now() - FRESH - Duration::from_millis(1));
            state.rate = INITIAL_RATE * 3;
        }
        assert_eq!(rate.rate_bytes_s(), INITIAL_RATE);
    }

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
