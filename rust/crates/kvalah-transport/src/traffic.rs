//! A shared, bounded egress bucket for large transfer bodies. Control bodies
//! bypass the bucket and keep their own transport slots.
use crate::TransportError;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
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
const BASELINE_AGE: Duration = Duration::from_secs(6);
const PATH_RETENTION: Duration = Duration::from_secs(60);
const PATH_LIMIT: usize = 16;
const DECISION_LIMIT: usize = 128;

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
    started: Instant,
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
    confirmed: u64,
    rate_reason: &'static str,
    bodies: usize,
    last_data_at: Option<Instant>,
    decisions: VecDeque<Value>,
    decision_seq: u64,
}

struct Delivery {
    source: String,
    at: Instant,
    rate: u64,
    interval: Duration,
}

struct PathRtt {
    source: String,
    seen_at: Instant,
    minimum: Duration,
    minimum_at: Instant,
    reference: Duration,
    tail: Duration,
    unloaded: Option<UnloadedRtt>,
}

struct UnloadedRtt {
    since: Instant,
    minimum: Duration,
    minimum_at: Instant,
}

pub(crate) struct TransferActivity(Arc<Mutex<Bucket>>);

impl Drop for TransferActivity {
    fn drop(&mut self) {
        let mut bucket = self.0.lock().expect("traffic bucket");
        bucket.bodies -= 1;
        bucket.last_data_at = Some(Instant::now());
    }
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
                started: now,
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
                confirmed: 0,
                rate_reason: "initial",
                bodies: 0,
                last_data_at: None,
                decisions: VecDeque::new(),
                decision_seq: 0,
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
            let before = bucket.rate;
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
            bucket.record(now, before, "path_reset", None);
        }
    }

    pub(crate) fn track_body(&self) -> Option<TransferActivity> {
        self.is_automatic().then(|| {
            self.bucket.lock().expect("traffic bucket").bodies += 1;
            TransferActivity(self.bucket.clone())
        })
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
        bucket.confirmed += credited;
        let rate = (u128::from(credited) * 1000 / interval.as_millis()) as u64;
        if let Some(entry) = bucket
            .deliveries
            .iter_mut()
            .find(|entry| entry.source == source)
        {
            entry.at = now;
            entry.rate = rate;
            entry.interval = interval;
        } else if bucket.deliveries.len() < PATH_LIMIT {
            bucket.deliveries.push(Delivery {
                source: source.to_owned(),
                at: now,
                rate,
                interval,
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
        if self.is_automatic() {
            bucket.expire_observations(now);
            bucket.observe_automatic(source, reference, tail, now, self.ceiling);
            return;
        }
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

    /// Read the bounded decision window. A cursor outside it must be reported as a gap.
    pub fn decision_page(&self, after: u64) -> Value {
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        if self.is_automatic() {
            bucket.expire_observations(Instant::now());
        }
        let oldest = bucket.decision_seq + 1 - bucket.decisions.len() as u64;
        let gap = after > bucket.decision_seq || after.saturating_add(1) < oldest;
        let decisions = if gap {
            Vec::new()
        } else {
            bucket
                .decisions
                .iter()
                .skip((after + 1 - oldest) as usize)
                .collect()
        };
        json!({"oldest":oldest,"latest":bucket.decision_seq,"gap":gap,"decisions":decisions})
    }

    pub(crate) fn frame_bytes(&self) -> usize {
        self.frame_for(self.rate_bytes_s()) as usize
    }

    fn frame_for(&self, rate: u64) -> u64 {
        if self.is_automatic() {
            // Reserve room for the next frame even at high rates. Late
            // wakeups may spend that credit without extending the burst.
            frame_bytes(rate).min(AUTOMATIC_BURST_LIMIT / 2)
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
                let capacity = (self.burst_for(bucket.rate) as f64).max(bytes);
                match bucket.take(now, charge, capacity) {
                    Some(wait) => wait,
                    None => return,
                }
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
            let before = self.rate;
            self.rate = self.rate.min(INITIAL_RATE);
            self.rate_reason = "feedback_expired";
            self.reference = None;
            self.deliveries.clear();
            self.reported = self.released;
            self.record(now, before, "feedback_expired", None);
            self.last_feedback = None;
            self.quiet = 0;
            self.tokens = 0.0;
            self.at = now;
        }
    }

    fn path_sample(
        &mut self,
        source: &str,
        reference: Duration,
        tail: Duration,
        now: Instant,
    ) -> Option<usize> {
        self.references
            .retain(|path| now - path.seen_at <= PATH_RETENTION);
        let unload = self.bodies == 0 && self.last_data_at.is_none_or(|at| now - at >= FRESH);
        if let Some(index) = self
            .references
            .iter()
            .position(|path| path.source == source)
        {
            let path = &mut self.references[index];
            if now - path.seen_at > FRESH {
                path.unloaded = None;
            }
            path.seen_at = now;
            path.reference = reference;
            path.tail = tail;
            if reference <= path.minimum {
                path.minimum = reference;
                path.minimum_at = now;
                path.unloaded = None;
            } else if unload && tail - reference <= Duration::from_millis(30) {
                if path
                    .unloaded
                    .as_ref()
                    .is_some_and(|sample| self.last_data_at.is_some_and(|at| at >= sample.since))
                {
                    path.unloaded = None;
                }
                let sample = path.unloaded.get_or_insert(UnloadedRtt {
                    since: now,
                    minimum: reference,
                    minimum_at: now,
                });
                if reference <= sample.minimum {
                    sample.minimum = reference;
                    sample.minimum_at = now;
                }
                // Raise the baseline only from a clean window of observations
                // with no local data bodies. An old minimum under sustained
                // load still protects Control from a genuine queue.
                if now - path.minimum_at >= BASELINE_AGE && now - sample.since >= FRESH {
                    path.minimum = sample.minimum;
                    path.minimum_at = sample.minimum_at;
                    path.unloaded = None;
                    self.record(now, self.rate, "idle_baseline_refresh", Some(index));
                }
            } else {
                path.unloaded = None;
            }
            return Some(index);
        }
        if self.references.len() >= PATH_LIMIT {
            return None;
        }
        let index = self.references.len();
        self.references.push(PathRtt {
            source: source.to_owned(),
            seen_at: now,
            minimum: reference,
            minimum_at: now,
            reference,
            tail,
            unloaded: None,
        });
        Some(index)
    }

    fn observe_automatic(
        &mut self,
        source: &str,
        reference: Duration,
        tail: Duration,
        now: Instant,
        cap: u64,
    ) {
        let Some(current) = self.path_sample(source, reference, tail, now) else {
            return;
        };
        if self
            .last_feedback
            .is_some_and(|at| now - at < FEEDBACK_INTERVAL)
        {
            return;
        }
        let (path, queue) = self
            .references
            .iter()
            .enumerate()
            .filter(|(_, path)| now - path.seen_at <= FRESH)
            .map(|(index, path)| (index, path.tail.saturating_sub(path.minimum)))
            .max_by_key(|&(index, queued)| (queued, index == current))
            .expect("the current path is fresh");
        self.deliveries.retain(|entry| now - entry.at <= FRESH);
        let before = self.rate;
        let before_reason = self.rate_reason;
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
        if self.rate != before || self.rate_reason != before_reason {
            self.record(now, before, self.rate_reason, Some(path));
        }
    }

    fn record(&mut self, now: Instant, before: u64, reason: &'static str, path: Option<usize>) {
        let path = path.map(|index| &self.references[index]);
        let delivery = path.and_then(|path| {
            self.deliveries
                .iter()
                .find(|delivery| delivery.source == path.source)
        });
        let millis = |d: Duration| d.as_millis() as u64;
        self.decision_seq += 1;
        let event = json!({
            "seq":self.decision_seq,"mono_ms":millis(now - self.started),
            "source":path.map(|p| p.source.as_str()),
            "rtt_ms":path.map(|p| millis(p.reference)),"tail_ms":path.map(|p| millis(p.tail)),
            "baseline_ms":path.map(|p| millis(p.minimum)),
            "baseline_age_ms":path.map(|p| millis(now - p.minimum_at)),
            "queue_ms":path.map(|p| millis(p.tail.saturating_sub(p.minimum))),
            "control_age_ms":path.map(|p| millis(now - p.seen_at)),
            "feedback_age_ms":self.last_feedback.map(|at| millis(now - at)),
            "feedback_fresh":self.last_feedback.is_some_and(|at| now - at <= FRESH),
            "rate_before_bytes_s":before,"rate_after_bytes_s":self.rate,"reason":reason,
            "released_bytes":self.released,"confirmed_bytes":self.confirmed,
            "goodput_bytes_s":delivery.map(|d| d.rate),
            "goodput_interval_ms":delivery.map(|d| millis(d.interval)),
            "goodput_age_ms":delivery.map(|d| millis(now - d.at))
        });
        if self.decisions.len() == DECISION_LIMIT {
            self.decisions.pop_front();
        }
        self.decisions.push_back(event);
    }

    fn take(&mut self, now: Instant, charge: u64, capacity: f64) -> Option<Duration> {
        self.refill(now);
        self.tokens = self.tokens.min(capacity);
        let bytes = charge as f64;
        if self.tokens < bytes {
            return Some(Duration::from_secs_f64(
                (bytes - self.tokens) / self.rate as f64,
            ));
        }
        self.tokens -= bytes;
        self.released = self.released.saturating_add(charge);
        self.last_data_at = Some(now);
        None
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

    #[tokio::test(start_paused = true)]
    async fn idle_path_relearns_a_stable_increase_in_base_rtt() {
        let pacer = TrafficController::automatic();
        pacer.observe_control_from("worker", Duration::from_millis(10));
        for _ in 0..24 {
            tokio::time::advance(Duration::from_millis(500)).await;
            pacer.observe_control_from("worker", Duration::from_millis(80));
        }
        let bucket = pacer.bucket.lock().unwrap();
        assert_eq!(bucket.references[0].minimum, Duration::from_millis(80));
        drop(bucket);
        let page = pacer.decision_page(0);
        let event = page["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["reason"] == "idle_baseline_refresh")
            .unwrap();
        assert_eq!(event["baseline_ms"], 80);
        assert_eq!(event["queue_ms"], 0);
        assert_eq!(event["released_bytes"], 0);
    }

    #[tokio::test(start_paused = true)]
    async fn queued_body_protects_the_baseline_and_other_paths_cannot_mask_it() {
        let pacer = TrafficController::automatic();
        pacer.observe_control_from("near", Duration::from_millis(10));
        pacer.observe_control_from("far", Duration::from_millis(300));
        let active_body = pacer.track_body();
        for _ in 0..24 {
            tokio::time::advance(Duration::from_millis(500)).await;
            pacer.observe_control_from("far", Duration::from_millis(300));
            pacer.observe_control_from("near", Duration::from_millis(80));
        }
        assert_eq!(pacer.rate_bytes_s(), MIN_RATE);
        assert_eq!(
            pacer.bucket.lock().unwrap().references[0].minimum,
            Duration::from_millis(10)
        );
        drop(active_body);
        for _ in 0..14 {
            tokio::time::advance(Duration::from_millis(500)).await;
            pacer.observe_control_from("near", Duration::from_millis(80));
        }
        assert_eq!(
            pacer.bucket.lock().unwrap().references[0].minimum,
            Duration::from_millis(80)
        );
    }

    #[test]
    fn automatic_late_timer_preserves_credit_and_the_existing_burst_at_high_rate() {
        let rate = 512_000;
        let pacer = TrafficController::with_rates(rate, MAX_AUTO_RATE, Pacing::Automatic);
        let frame = pacer.frame_for(rate);
        let burst = pacer.burst_for(rate);
        assert_eq!((frame, burst), (2048, 4096));
        let mut bucket = pacer.bucket.lock().unwrap();
        let start = bucket.at;
        let late = start + Duration::from_millis(6);
        assert_eq!(bucket.take(late, frame, burst as f64), None);
        assert_eq!(
            bucket.take(late, frame, burst as f64),
            Some(Duration::from_millis(2))
        );
        assert_eq!(
            bucket.take(start + Duration::from_millis(8), frame, burst as f64),
            None
        );
        let late = start + Duration::from_secs(1);
        assert_eq!(bucket.take(late, frame, burst as f64), None);
        assert_eq!(bucket.take(late, frame, burst as f64), None);
        assert_eq!(
            bucket.take(late, frame, burst as f64),
            Some(Duration::from_millis(4))
        );
    }

    #[tokio::test]
    async fn measure_automatic_frame_pacing() {
        for setting in [56_000, 80_000, 160_000, 512_000, 1_000_000] {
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
