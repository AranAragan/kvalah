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
const AUTOMATIC_BURST_LIMIT: u64 = 16 * 1024;
const FEEDBACK_INTERVAL: Duration = Duration::from_millis(250);
const INITIAL_RATE: u64 = 80_000;
const MIN_RATE: u64 = 56_000;
pub const AUTOMATIC_START_PART_BYTES: u64 = 512 << 10;
/// Start new result uploads with smaller durable ACK boundaries. The opposite
/// direction has its own receive feedback and may keep its larger layout.
pub const AUTOMATIC_UPLOAD_PART_BYTES: u64 = 256 << 10;
const MAX_AUTO_RATE: u64 = 25_000_000;
const FRESH: Duration = Duration::from_secs(3);
const BASELINE_AGE: Duration = Duration::from_secs(6);
const PATH_RETENTION: Duration = Duration::from_secs(60);
const PATH_LIMIT: usize = 16;
const DECISION_LIMIT: usize = 512;
const CONTROL_WINDOW: usize = 4;
const CONTROL_INTERVAL: Duration = Duration::from_millis(500);
const CONTROL_MAX_GAP: Duration = Duration::from_secs(3);
const QUIET_QUEUE: Duration = Duration::from_millis(30);
const BUSY_QUEUE: Duration = Duration::from_millis(65);
const BASELINE_PROBE: Duration = Duration::from_millis(1600);
const MAX_BASELINE_PROBE: Duration = Duration::from_secs(8);
const PROBE_DRAIN: Duration = Duration::from_millis(350);

/// A signed measurement already attributed to a current Coordinator session.
pub struct LinkObservation<'a> {
    pub source: &'a str,
    pub session: &'a str,
    pub signed_at_ms: u64,
    pub measurement_age: Duration,
    pub rtt: Duration,
    pub interval: Duration,
    pub payload: LinkPayload,
    pub timing: LinkTiming,
}

#[derive(Clone, Copy, Default)]
pub struct LinkTiming {
    /// Coordinator wall clock minus signed Worker timestamp, in milliseconds.
    pub signed_timestamp_delta_ms: i64,
    /// Worker monotonic age at the start of the current probe.
    pub worker_control_age_ms: u64,
    pub worker_clock_sample_age_ms: Option<u64>,
    pub worker_clock_uncertainty_ms: Option<u64>,
    /// Coordinator monotonic time waiting for the Store actor.
    pub coordinator_queue_ms: u64,
    /// Coordinator monotonic time to reach the authenticated link-sample branch.
    pub coordinator_dispatch_ms: u64,
}

pub enum LinkPayload {
    Delta(u64),
    Cumulative { total: u64, interval_bytes: u64 },
}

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
    sending: Arc<tokio::sync::Mutex<()>>,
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
    decision_at: Instant,
    quiet: u8,
    preflight_at: Instant,
    references: Vec<PathRtt>,
    released: u64,
    reported: u64,
    confirmed: u64,
    rate_reason: &'static str,
    bodies: usize,
    last_data_at: Option<Instant>,
    baseline_probe: Option<BaselineProbe>,
    last_probe_at: Option<Instant>,
    pacing_wait_us: u64,
    decisions: VecDeque<Value>,
    decision_seq: u64,
    decision_epoch: String,
}

struct Delivery {
    at: Instant,
    rate: u64,
    bytes: u64,
    interval: Duration,
}

struct PathRtt {
    source: String,
    session: Option<String>,
    signed_at_ms: Option<u64>,
    epoch: u64,
    received_total: Option<u64>,
    seen_at: Instant,
    minimum: Option<Duration>,
    minimum_at: Instant,
    reference: Duration,
    measured_at: Instant,
    recent: VecDeque<(Instant, Duration)>,
    dirty: bool,
    bodies: usize,
    last_data_at: Option<Instant>,
    released: u64,
    reported: u64,
    delivery: Option<Delivery>,
    last_delivery_at: Option<Instant>,
    limit: Option<u64>,
    tokens: f64,
    updated_at: Instant,
    unloaded: Option<UnloadedRtt>,
}

struct UnloadedRtt {
    since: Instant,
    minimum: Duration,
    minimum_at: Instant,
    maximum: Duration,
}

struct BaselineProbe {
    start: Instant,
    until: Instant,
    refreshed: bool,
}

pub(crate) struct TransferActivity {
    bucket: Arc<Mutex<Bucket>>,
    source: String,
}

impl Drop for TransferActivity {
    fn drop(&mut self) {
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        bucket.bodies -= 1;
        let now = Instant::now();
        if let Some(index) = bucket
            .references
            .iter()
            .position(|path| path.source == self.source)
        {
            let path = &mut bucket.references[index];
            path.bodies = path.bodies.saturating_sub(1);
            if !path.loaded(now) && path.update_limit(None, now) {
                let rate = bucket.rate;
                bucket.record(now, rate, "path_limit_released_idle", Some(index));
            }
        }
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

    pub(crate) fn managed_part_width(&self) -> u64 {
        let floor = match self.mode {
            Pacing::Automatic => MIN_RATE,
            Pacing::Adaptive => self.ceiling / 4,
            Pacing::Fixed => self.ceiling,
        };
        // Leave room in the 30-second receiver window for a second body and ACK.
        let width = floor * 12;
        (1_u64 << width.ilog2()).min(AUTOMATIC_UPLOAD_PART_BYTES)
    }

    pub(crate) fn minimum_send_time(&self, bytes: usize) -> Duration {
        Duration::from_millis((bytes as u64).saturating_mul(1000).div_ceil(self.ceiling))
    }

    pub(crate) fn mode(&self) -> Pacing {
        self.mode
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
                decision_at: now,
                quiet: 0,
                preflight_at: now,
                references: Vec::new(),
                released: 0,
                reported: 0,
                confirmed: 0,
                rate_reason: "initial",
                bodies: 0,
                last_data_at: None,
                baseline_probe: None,
                last_probe_at: None,
                pacing_wait_us: 0,
                decisions: VecDeque::new(),
                decision_seq: 0,
                decision_epoch: journal_epoch(),
            })),
            sending: Arc::new(tokio::sync::Mutex::new(())),
            ceiling,
            mode,
        }
    }

    pub fn is_automatic(&self) -> bool {
        self.mode == Pacing::Automatic
    }

    pub fn ceiling_bytes_s(&self) -> u64 {
        self.ceiling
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
            for path in &mut bucket.references {
                path.reset(now);
            }
            bucket.reported = bucket.released;
            bucket.quiet = 0;
            bucket.decision_at = now;
            bucket.preflight_at = now;
            bucket.baseline_probe = None;
            bucket.last_probe_at = None;
            bucket.rate_reason = "path_reset";
            bucket.record(now, before, "path_reset", None);
        }
    }

    pub(crate) fn track_body(&self) -> Option<TransferActivity> {
        self.track_body_for("")
    }

    pub(crate) fn track_body_for(&self, source: &str) -> Option<TransferActivity> {
        self.is_automatic().then(|| {
            let mut bucket = self.bucket.lock().expect("traffic bucket");
            bucket.bodies += 1;
            if let Some(index) = bucket.path(source, Instant::now()) {
                bucket.references[index].bodies += 1;
            }
            TransferActivity {
                bucket: self.bucket.clone(),
                source: source.to_owned(),
            }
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
        if !self.is_automatic() {
            return;
        }
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        let now = Instant::now();
        bucket.advance(now, self.ceiling);
        if let Some(index) = bucket.path(source, now) {
            bucket.credit(index, bytes, interval, limit, now);
        }
    }

    pub fn observe_link(&self, sample: LinkObservation<'_>) {
        if !self.is_automatic() {
            self.observe_control_from(sample.source, sample.rtt);
            return;
        }
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        let now = Instant::now();
        bucket.advance(now, self.ceiling);
        let Some(index) = bucket.path(sample.source, now) else {
            return;
        };
        if !bucket.identify_link(index, &sample, now) {
            return;
        }
        let path = &mut bucket.references[index];
        let bytes = match sample.payload {
            LinkPayload::Delta(bytes) => bytes,
            LinkPayload::Cumulative {
                total,
                interval_bytes,
            } => {
                let delta = path.received_total.map_or(total, |before| total - before);
                path.received_total = Some(total);
                delta.min(interval_bytes)
            }
        };
        bucket.credit(
            index,
            bytes,
            sample.interval,
            Duration::from_millis(2500),
            now,
        );
        bucket.control(index, sample.rtt, sample.measurement_age, now);
        let rate = bucket.rate;
        bucket.record_link(now, rate, "link_measurement_accepted", index, &sample, None);
    }

    /// Measurements originate from a successful control request on this path.
    /// A single spike can reduce the data rate. Recovery requires a quiet streak.
    pub fn observe_control(&self, rtt: Duration) {
        self.observe_control_from("", rtt);
    }

    pub fn observe_control_from(&self, source: &str, rtt: Duration) {
        if self.is_automatic() {
            if rtt <= Duration::from_secs(15) {
                let mut bucket = self.bucket.lock().expect("traffic bucket");
                let now = Instant::now();
                bucket.advance(now, self.ceiling);
                if let Some(index) = bucket.path(source, now) {
                    bucket.control(index, rtt, Duration::ZERO, now);
                }
            }
        } else {
            self.observe_tail_from(source, rtt, rtt);
        }
    }

    pub fn observe_tail(&self, reference: Duration, tail: Duration) {
        self.observe_tail_from("", reference, tail);
    }

    pub fn observe_tail_from(&self, source: &str, reference: Duration, tail: Duration) {
        self.observe_path(source, reference, tail);
    }

    fn observe_path(&self, source: &str, reference: Duration, tail: Duration) {
        // Heartbeat percentiles are a history, without a timestamp per RTT.
        // Only comparable live RTTs take part in automatic rate decisions.
        if self.mode != Pacing::Adaptive
            || source.len() > 128
            || reference > tail
            || tail > Duration::from_secs(15)
        {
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
            bucket.advance(Instant::now(), self.ceiling);
        }
        bucket.rate
    }

    pub fn observation(&self) -> (u64, u64, &'static str) {
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        if self.is_automatic() {
            bucket.advance(Instant::now(), self.ceiling);
        }
        (bucket.rate, bucket.released, bucket.rate_reason)
    }

    /// Resume a bounded decision journal only with a cursor from this instance.
    pub fn decision_page(&self, epoch: Option<&str>, after: u64, limit: usize) -> Value {
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        if self.is_automatic() {
            bucket.advance(Instant::now(), self.ceiling);
        }
        let oldest = bucket.decision_seq + 1 - bucket.decisions.len() as u64;
        let same_epoch = epoch.map_or(after == 0, |value| value == bucket.decision_epoch);
        let gap = !same_epoch || after > bucket.decision_seq || after.saturating_add(1) < oldest;
        let decisions = if gap {
            Vec::new()
        } else {
            bucket
                .decisions
                .iter()
                .skip((after + 1 - oldest) as usize)
                .take(limit.clamp(1, DECISION_LIMIT))
                .collect()
        };
        json!({"epoch":bucket.decision_epoch,"oldest":oldest,"latest":bucket.decision_seq,
            "gap":gap,"decisions":decisions})
    }

    pub(crate) fn frame_bytes(&self) -> usize {
        self.frame_for(self.rate_bytes_s()) as usize
    }

    fn frame_for(&self, rate: u64) -> u64 {
        if self.is_automatic() {
            // Aim for one frame per 10 ms. Keep space for at most one more
            // frame so a coarse timer wake can spend already earned credit.
            frame_bytes(rate).min(AUTOMATIC_BURST_LIMIT / 2)
        } else {
            frame_bytes(rate)
        }
    }

    fn burst_for(&self, rate: u64) -> u64 {
        let frame = self.frame_for(rate);
        if self.is_automatic() {
            // This cap is independent of artifact size and elapsed idle time.
            (frame * 2).min(AUTOMATIC_BURST_LIMIT)
        } else {
            frame
        }
    }

    pub(crate) async fn send(&self, bytes: usize) {
        self.send_to("", bytes).await;
    }

    pub(crate) async fn send_to(&self, source: &str, bytes: usize) {
        // A frame submitted before a reduction still fits the previous burst.
        // Resetting the future drops the queue entry without charging any tokens.
        let charge = bytes as u64;
        let bytes = charge as f64;
        let mut ordered = None;
        loop {
            if self.is_automatic() && ordered.is_none() {
                ordered = Some(self.sending.lock().await);
            }
            let (wait, keep_order) = {
                let mut bucket = self.bucket.lock().expect("traffic bucket");
                let now = Instant::now();
                if self.is_automatic() {
                    bucket.advance(now, self.ceiling);
                }
                let capacity = (self.burst_for(bucket.rate) as f64).max(bytes);
                bucket.try_send(source, now, charge, capacity)
            };
            let Some(wait) = wait else { return };
            if !keep_order {
                ordered = None;
            }
            let start = Instant::now();
            // A fractional token deficit can round to zero nanoseconds. Do
            // not spin at one instant or forgive the deficit. Recheck after
            // at least one timer tick, including the per-peer bucket.
            sleep(if wait.is_zero() {
                Duration::from_millis(1)
            } else {
                wait
            })
            .await;
            if self.is_automatic() {
                let mut bucket = self.bucket.lock().expect("traffic bucket");
                bucket.pacing_wait_us = bucket
                    .pacing_wait_us
                    .saturating_add(start.elapsed().as_micros() as u64);
            }
        }
    }
}

fn frame_bytes(rate: u64) -> u64 {
    (rate / 100).clamp(MIN_FRAME, MAX_FRAME)
}

fn journal_epoch() -> String {
    let mut bytes = [0; 16];
    let random = crate::tls::provider(crate::tls::KeyExchange::Preferred).secure_random;
    if random.fill(&mut bytes).is_ok() {
        return format!("{:032x}", u128::from_be_bytes(bytes));
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{:x}-{now:x}-{:x}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

impl PathRtt {
    fn new(source: &str, now: Instant) -> Self {
        Self {
            source: source.to_owned(),
            session: None,
            signed_at_ms: None,
            epoch: 1,
            received_total: None,
            seen_at: now,
            minimum: None,
            minimum_at: now,
            reference: Duration::ZERO,
            measured_at: now,
            recent: VecDeque::new(),
            dirty: false,
            bodies: 0,
            last_data_at: None,
            released: 0,
            reported: 0,
            delivery: None,
            last_delivery_at: None,
            limit: None,
            tokens: 0.0,
            updated_at: now,
            unloaded: None,
        }
    }

    fn reset(&mut self, now: Instant) {
        let fresh = Self::new(&self.source, now);
        let previous = std::mem::replace(self, fresh);
        self.epoch = previous.epoch.saturating_add(1);
        self.bodies = previous.bodies;
        self.released = previous.released;
        self.reported = previous.released;
    }

    fn queue(&self, now: Instant) -> Option<Duration> {
        let baseline = self.minimum?;
        if !self.control_fresh(now) {
            return None;
        }
        let mut samples = [Duration::ZERO; CONTROL_WINDOW];
        let mut count = 0;
        let mut newer = None;
        // Serialized probes arrive at most once per RTT. Use an uninterrupted
        // sequence as supporting context for the newest, fresh measurement.
        for &(at, value) in self.recent.iter().rev() {
            if let Some((later, rtt)) = newer {
                let bound =
                    (value.max(rtt).max(CONTROL_INTERVAL) + CONTROL_INTERVAL).min(CONTROL_MAX_GAP);
                if at >= later || later - at > bound {
                    break;
                }
            }
            samples[count] = value.saturating_sub(baseline);
            count += 1;
            newer = Some((at, value));
        }
        if count < 3 {
            return None;
        }
        samples[..count].sort_unstable();
        // The lower median of four samples requires three inflated RTTs.
        Some(samples[(count - 1) / 2])
    }

    fn control_fresh(&self, now: Instant) -> bool {
        self.minimum.is_some() && now - self.measured_at <= FRESH
    }

    fn probe_duration(&self, now: Instant) -> Duration {
        let cadence = self
            .recent
            .iter()
            .rev()
            .nth(1)
            .map(|(at, _)| self.measured_at.saturating_duration_since(*at))
            .unwrap_or(CONTROL_INTERVAL)
            .clamp(CONTROL_INTERVAL, CONTROL_MAX_GAP);
        // A probe must start after drain, complete its RTT, then reach the
        // Coordinator in the following signed report. Allow two such samples.
        (PROBE_DRAIN + self.reference + cadence * 2 + (now - self.measured_at))
            .clamp(BASELINE_PROBE, MAX_BASELINE_PROBE)
    }

    fn loaded(&self, now: Instant) -> bool {
        self.bodies != 0 || self.last_data_at.is_some_and(|at| now - at <= FRESH)
    }

    fn update_limit(&mut self, limit: Option<u64>, now: Instant) -> bool {
        if self.limit != limit {
            self.tokens = 0.0;
            self.updated_at = now;
            self.limit = limit;
            return true;
        }
        false
    }
}

impl Bucket {
    fn path(&mut self, source: &str, now: Instant) -> Option<usize> {
        if source.len() > 128 {
            return None;
        }
        if let Some(index) = self
            .references
            .iter()
            .position(|path| path.source == source)
        {
            return Some(index);
        }
        if self.references.len() == PATH_LIMIT {
            let index = self
                .references
                .iter()
                .enumerate()
                .filter(|(_, path)| path.bodies == 0)
                .min_by_key(|(_, path)| (now - path.seen_at <= PATH_RETENTION, path.seen_at))
                .map(|(index, _)| index)?;
            let path = &self.references[index];
            self.reported = self.reported.saturating_add(path.released - path.reported);
            self.references.swap_remove(index);
        }
        let index = self.references.len();
        self.references.push(PathRtt::new(source, now));
        Some(index)
    }

    fn identify_link(&mut self, index: usize, sample: &LinkObservation<'_>, now: Instant) -> bool {
        let rejection = if sample.rtt > Duration::from_millis(2500) {
            Some("control_rtt")
        } else if sample.measurement_age > FRESH {
            Some("measurement_age")
        } else {
            None
        };
        if rejection.is_some() {
            self.record_link(
                now,
                self.rate,
                "link_measurement_stale",
                index,
                sample,
                rejection,
            );
            return false;
        }
        let path = &self.references[index];
        let new_session = path
            .session
            .as_deref()
            .is_some_and(|value| value != sample.session);
        let counter_reversed = !new_session
            && matches!(sample.payload, LinkPayload::Cumulative { total, .. }
                if path.received_total.is_some_and(|before| total < before));
        if (!new_session
            && path
                .signed_at_ms
                .is_some_and(|at| sample.signed_at_ms <= at))
            || counter_reversed
        {
            let condition = if counter_reversed {
                "received_counter"
            } else {
                "signed_timestamp"
            };
            self.record_link(
                now,
                self.rate,
                "link_out_of_order",
                index,
                sample,
                Some(condition),
            );
            return false;
        }
        if new_session {
            let path = &mut self.references[index];
            self.reported = self.reported.saturating_add(path.released - path.reported);
            path.reset(now);
            self.record(now, self.rate, "link_session_changed", Some(index));
        }
        let path = &mut self.references[index];
        if path.session.is_none() {
            path.session = Some(sample.session.to_owned());
        }
        path.signed_at_ms = Some(sample.signed_at_ms);
        true
    }

    fn credit(
        &mut self,
        index: usize,
        bytes: u64,
        interval: Duration,
        limit: Duration,
        now: Instant,
    ) {
        if !(Duration::from_millis(150)..=limit).contains(&interval) || bytes > 64 * 1024 * 1024 {
            self.record(
                now,
                self.rate,
                "delivery_interval_or_size_rejected",
                Some(index),
            );
            return;
        }
        let path = &mut self.references[index];
        let credited = bytes
            .min(path.released - path.reported)
            .min(self.released - self.reported);
        if credited == 0 {
            if bytes > 0 {
                self.record(
                    now,
                    self.rate,
                    "delivery_without_released_bytes",
                    Some(index),
                );
            }
            return;
        }
        path.reported += credited;
        self.reported += credited;
        self.confirmed = self.confirmed.saturating_add(credited);
        path.last_delivery_at = Some(now);
        path.delivery = Some(Delivery {
            at: now,
            rate: (u128::from(credited) * 1000 / interval.as_millis()) as u64,
            bytes: credited,
            interval,
        });
    }

    fn control(&mut self, index: usize, rtt: Duration, age: Duration, now: Instant) {
        let measured_at = now - age;
        let unloaded = self.bodies == 0 && self.last_data_at.is_none_or(|at| now - at >= FRESH);
        let path = &mut self.references[index];
        let probe_window = self.baseline_probe.as_ref().and_then(|probe| {
            let sampled_from = measured_at.checked_sub(rtt)?;
            (sampled_from >= probe.start + PROBE_DRAIN
                && path
                    .last_delivery_at
                    .is_none_or(|delivered| delivered < sampled_from))
            .then_some(probe.start)
        });
        if now - path.seen_at > FRESH {
            path.unloaded = None;
            path.recent.clear();
        }
        path.seen_at = now;
        path.reference = rtt;
        path.measured_at = measured_at;
        path.dirty = true;
        self.last_feedback = Some(now);
        if path.recent.len() == CONTROL_WINDOW {
            path.recent.pop_front();
        }
        path.recent.push_back((measured_at, rtt));

        if path.minimum.is_none_or(|baseline| rtt <= baseline) {
            path.minimum = Some(rtt);
            path.minimum_at = measured_at;
            path.unloaded = None;
            return;
        }
        if !(unloaded || probe_window.is_some()) {
            path.unloaded = None;
            return;
        }
        if path.unloaded.as_ref().is_some_and(|sample| {
            self.last_data_at.is_some_and(|at| at >= sample.since)
                || probe_window.is_some_and(|start| sample.since < start)
                || sample.maximum.max(rtt) - sample.minimum.min(rtt) > QUIET_QUEUE
        }) {
            path.unloaded = None;
        }
        let clean = path.unloaded.get_or_insert(UnloadedRtt {
            since: measured_at,
            minimum: rtt,
            minimum_at: measured_at,
            maximum: rtt,
        });
        clean.maximum = clean.maximum.max(rtt);
        if rtt <= clean.minimum {
            clean.minimum = rtt;
            clean.minimum_at = measured_at;
        }
        let window = if probe_window.is_some() {
            Duration::from_millis(400)
        } else {
            FRESH
        };
        if now - path.minimum_at >= BASELINE_AGE
            && measured_at.saturating_duration_since(clean.since) >= window
        {
            path.minimum = Some(clean.minimum);
            path.minimum_at = clean.minimum_at;
            path.unloaded = None;
            if probe_window.is_some() {
                self.baseline_probe.as_mut().unwrap().refreshed = true;
            }
            self.record(
                now,
                self.rate,
                if probe_window.is_some() {
                    "quiet_probe_baseline_refresh"
                } else {
                    "idle_baseline_refresh"
                },
                Some(index),
            );
        }
    }

    fn advance(&mut self, now: Instant, cap: u64) {
        if self
            .baseline_probe
            .as_ref()
            .is_some_and(|probe| now >= probe.until)
        {
            let finished = self.baseline_probe.take().unwrap();
            self.at = now;
            self.tokens = 0.0;
            self.record(
                now,
                self.rate,
                if finished.refreshed {
                    "baseline_probe_completed"
                } else {
                    "baseline_probe_insufficient_feedback"
                },
                None,
            );
        }
        if self.last_feedback.is_some_and(|at| now - at > FRESH) {
            let before = self.rate;
            self.rate = self.rate.min(INITIAL_RATE);
            self.rate_reason = "feedback_expired";
            self.last_feedback = None;
            self.quiet = 0;
            self.tokens = 0.0;
            self.at = now;
            self.record(now, before, "feedback_expired", None);
        }
        if now - self.decision_at < FEEDBACK_INTERVAL {
            return;
        }
        self.decision_at = now;
        let mut fresh = 0;
        let mut busy = 0;
        let mut quiet = 0;
        let mut observed = 0_u64;
        let mut decision_source = None;
        let mut suspect = None;
        let mut new_sample = false;
        let mut updated_paths = [false; PATH_LIMIT];
        let mut path_changes = [None; PATH_LIMIT];
        for (index, path) in self.references.iter_mut().enumerate() {
            let updated = std::mem::take(&mut path.dirty);
            updated_paths[index] = updated;
            let queue = path.queue(now);
            let active = path.loaded(now);
            if path
                .delivery
                .as_ref()
                .is_some_and(|delivery| now - delivery.at > FRESH)
            {
                path.delivery = None;
            }
            if !active {
                if path.update_limit(None, now) {
                    path_changes[index] = Some("path_limit_released_idle");
                }
                continue;
            }
            if !path.control_fresh(now) {
                if path.limit.is_none()
                    && path.minimum.is_some()
                    && self.rate > INITIAL_RATE
                    && path.update_limit(Some(INITIAL_RATE), now)
                {
                    path_changes[index] = Some("path_limit_stale_control");
                }
                continue;
            }
            fresh += 1;
            new_sample |= updated;
            if let Some(delivery) = &path.delivery {
                observed = observed.saturating_add(delivery.rate);
            }
            if let Some(queue) = queue {
                if queue >= BUSY_QUEUE {
                    busy += 1;
                    decision_source = Some(index);
                } else if queue <= QUIET_QUEUE {
                    quiet += 1;
                    decision_source.get_or_insert(index);
                }
                if queue > QUIET_QUEUE && now - path.minimum_at >= BASELINE_AGE {
                    suspect.get_or_insert(index);
                }
            }
        }
        for (index, reason) in path_changes.into_iter().enumerate() {
            if let Some(reason) = reason {
                self.record(now, self.rate, reason, Some(index));
            }
        }
        if !new_sample || fresh == 0 || self.baseline_probe.is_some() {
            return;
        }

        let before = self.rate;
        let before_reason = self.rate_reason;
        if busy == fresh {
            self.refill(now);
            self.rate = (self.rate * 3 / 4).max(MIN_RATE).min(cap);
            self.rate_reason = "sustained_control_queue";
            self.quiet = 0;
        } else if quiet != 0 && observed >= self.rate * 3 / 4 {
            self.quiet += 1;
            if self.quiet >= 3 && now - self.preflight_at >= Duration::from_millis(1500) {
                self.refill(now);
                self.rate = (self.rate + self.rate / 4).min(cap);
                self.rate_reason = "quiet_control_and_goodput";
                self.quiet = 0;
            }
        } else {
            self.quiet = 0;
            self.rate_reason = if observed == 0 {
                "waiting_for_goodput"
            } else {
                "neutral_control"
            };
        }

        // If one path is congested while another is healthy, throttle that
        // path alone. Every frame is still charged against the shared uplink.
        for (index, &updated) in updated_paths.iter().take(self.references.len()).enumerate() {
            let path = &mut self.references[index];
            if !updated || !path.loaded(now) || !path.control_fresh(now) {
                continue;
            }
            let limit = match path.queue(now) {
                Some(queue) if queue >= BUSY_QUEUE && busy < fresh => Some(
                    path.limit
                        .unwrap_or(before)
                        .saturating_mul(3)
                        .div_ceil(4)
                        .max(MIN_RATE),
                ),
                Some(queue) if queue <= QUIET_QUEUE => path
                    .limit
                    .map(|rate| (rate + rate / 4).min(cap))
                    .filter(|rate| *rate < self.rate),
                _ if busy == fresh => None,
                _ => path.limit,
            };
            if path.update_limit(limit, now) {
                self.record(now, self.rate, "path_limit_changed", Some(index));
            }
        }
        if before != self.rate || before_reason != self.rate_reason || decision_source.is_some() {
            self.record(now, before, self.rate_reason, decision_source);
        }
        if let Some(index) = suspect
            && (fresh == 1 || busy == fresh)
            && self
                .last_probe_at
                .is_none_or(|at| now - at >= Duration::from_secs(15))
        {
            self.baseline_probe = Some(BaselineProbe {
                start: now,
                until: now + self.references[index].probe_duration(now),
                refreshed: false,
            });
            self.last_probe_at = Some(now);
            self.record(now, self.rate, "baseline_probe_started", Some(index));
        }
    }

    fn try_send(
        &mut self,
        source: &str,
        now: Instant,
        charge: u64,
        capacity: f64,
    ) -> (Option<Duration>, bool) {
        if let Some(probe) = &self.baseline_probe {
            return (Some(probe.until.saturating_duration_since(now)), true);
        }
        let index = self
            .references
            .iter()
            .position(|path| path.source == source);
        if let Some(index) = index {
            let path = &mut self.references[index];
            if let Some(rate) = path.limit {
                path.tokens = (path.tokens + (now - path.updated_at).as_secs_f64() * rate as f64)
                    .min(capacity);
                path.updated_at = now;
                if path.tokens < charge as f64 {
                    return (
                        Some(Duration::from_secs_f64(
                            (charge as f64 - path.tokens) / rate as f64,
                        )),
                        false,
                    );
                }
            }
        }
        if let Some(wait) = self.take(now, charge, capacity) {
            return (Some(wait), true);
        }
        if let Some(index) = index {
            let path = &mut self.references[index];
            path.released = path.released.saturating_add(charge);
            path.last_data_at = Some(now);
            if path.limit.is_some() {
                path.tokens -= charge as f64;
            }
        }
        (None, true)
    }

    fn record_link(
        &mut self,
        now: Instant,
        before: u64,
        reason: &'static str,
        index: usize,
        sample: &LinkObservation<'_>,
        rejection: Option<&'static str>,
    ) {
        self.record(now, before, reason, Some(index));
        if let Some(event) = self.decisions.back_mut() {
            let timing = sample.timing;
            event["link_sample"] = json!({
                "rejection":rejection,
                "data_in_flight":self.bodies > 0,
                "measurement_age_ms":sample.measurement_age.as_millis() as u64,
                "control_rtt_ms":sample.rtt.as_millis() as u64,
                "interval_ms":sample.interval.as_millis() as u64,
                "timing":{
                    "signed_timestamp_delta_ms":timing.signed_timestamp_delta_ms,
                    "worker_control_age_ms":timing.worker_control_age_ms,
                    "worker_clock_sample_age_ms":timing.worker_clock_sample_age_ms,
                    "worker_clock_uncertainty_ms":timing.worker_clock_uncertainty_ms,
                    "coordinator_queue_ms":timing.coordinator_queue_ms,
                    "coordinator_dispatch_ms":timing.coordinator_dispatch_ms,
                },
            });
        }
    }

    fn record(&mut self, now: Instant, before: u64, reason: &'static str, path: Option<usize>) {
        let path = path.map(|index| &self.references[index]);
        let delivery = path.and_then(|path| path.delivery.as_ref());
        let millis = |d: Duration| d.as_millis() as u64;
        self.decision_seq += 1;
        let event = json!({
            "seq":self.decision_seq,"mono_ms":millis(now - self.started),
            "source":path.map(|p| p.source.as_str()), "path_epoch":path.map(|p| p.epoch),
            "sample_kind":path.and_then(|p| p.minimum.map(|_| "live_rtt")),
            "rtt_ms":path.and_then(|p| p.minimum.map(|_| millis(p.reference))),
            "baseline_ms":path.and_then(|p| p.minimum.map(millis)),
            "baseline_age_ms":path.and_then(|p| p.minimum.map(|_| millis(now - p.minimum_at))),
            "queue_ms":path.and_then(|p| p.minimum.map(|base| millis(p.reference.saturating_sub(base)))),
            "decision_queue_ms":path.and_then(|p| p.queue(now)).map(millis),
            "control_age_ms":path.and_then(|p| p.minimum.map(|_| millis(now - p.measured_at))),
            "receive_age_ms":path.map(|p| millis(now - p.seen_at)),
            "feedback_age_ms":self.last_feedback.map(|at| millis(now - at)),
            "feedback_fresh":self.last_feedback.is_some_and(|at| now - at <= FRESH),
            "rate_before_bytes_s":before,"rate_after_bytes_s":self.rate,"reason":reason,
            "quiet_samples":self.quiet,"path_limit_bytes_s":path.and_then(|p| p.limit),
            "released_bytes":self.released,"confirmed_bytes":self.confirmed,
            "path_released_bytes":path.map(|p| p.released),
            "path_reported_bytes":path.map(|p| p.reported),"pacing_wait_us":self.pacing_wait_us,
            "probe_until_mono_ms":self.baseline_probe.as_ref().map(|probe| millis(probe.until - self.started)),
            "goodput_bytes_s":delivery.map(|d| d.rate),"goodput_payload_bytes":delivery.map(|d| d.bytes),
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

    #[test]
    fn stale_and_replayed_links_report_the_rejected_sample_without_raising_the_rate() {
        let pacer = TrafficController::automatic();
        let observe = |stamp, age, rtt| {
            pacer.observe_link(LinkObservation {
                source: "worker",
                session: "session",
                signed_at_ms: stamp,
                measurement_age: Duration::from_millis(age),
                rtt: Duration::from_millis(rtt),
                interval: Duration::from_millis(500),
                payload: LinkPayload::Delta(0),
                timing: LinkTiming {
                    signed_timestamp_delta_ms: -3440,
                    worker_control_age_ms: 400,
                    worker_clock_uncertainty_ms: Some(3551),
                    ..LinkTiming::default()
                },
            })
        };
        observe(20, 410, 20);
        observe(21, 3840, 105);
        observe(22, 410, 2501);
        observe(20, 410, 21);
        let page = pacer.decision_page(None, 0, 32);
        let events: Vec<_> = page["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["link_sample"].is_object())
            .collect();
        let sample = |index: usize| &events[index]["link_sample"];
        assert_eq!(sample(1)["rejection"], "measurement_age");
        assert_eq!(sample(1)["control_rtt_ms"], 105);
        assert_eq!(sample(1)["measurement_age_ms"], 3840);
        assert_eq!(sample(2)["rejection"], "control_rtt");
        assert_eq!(sample(3)["rejection"], "signed_timestamp");
        assert!(
            events
                .iter()
                .all(|event| event["rate_after_bytes_s"] == INITIAL_RATE)
        );
    }

    fn released(pacer: &TrafficController, peer: &str, bytes: u64) {
        let now = Instant::now();
        let mut bucket = pacer.bucket.lock().unwrap();
        let index = bucket.path(peer, now).unwrap();
        bucket.references[index].released += bytes;
        bucket.references[index].last_data_at = Some(now);
        bucket.released += bytes;
        bucket.last_data_at = Some(now);
    }

    #[tokio::test(start_paused = true)]
    async fn serial_previous_rtt_reports_support_bounded_growth() {
        for (rtt_ms, phase_ms) in [(2000, 0), (20, 49), (500, 149), (1000, 349), (2000, 499)] {
            let period_ms = 500_u64.max(rtt_ms);
            let period = Duration::from_millis(period_ms);
            let pacer = TrafficController::automatic();
            let _body = pacer.track_body_for("worker");
            let mut total = 0;
            tokio::time::advance(Duration::from_millis(phase_ms)).await;
            for counter in 1..=40_000 / period_ms {
                let bytes = pacer.rate_bytes_s().min(600_000) * period_ms / 1000;
                released(&pacer, "worker", bytes);
                total += bytes;
                tokio::time::advance(period).await;
                pacer.observe_link(LinkObservation {
                    source: "worker",
                    session: "verified",
                    signed_at_ms: phase_ms + counter * period_ms,
                    measurement_age: Duration::from_millis(period_ms - rtt_ms / 2),
                    rtt: Duration::from_millis(rtt_ms),
                    interval: period,
                    payload: LinkPayload::Cumulative {
                        total,
                        interval_bytes: bytes,
                    },
                    timing: LinkTiming::default(),
                });
            }
            tokio::time::advance(FEEDBACK_INTERVAL).await;
            let rate = pacer.rate_bytes_s();
            println!("RTT={rtt_ms}ms phase={phase_ms}ms rate_at_40s={rate}");
            assert!(
                rate >= 186_414,
                "40 seconds of successful probes: {rate} B/s"
            );
            tokio::time::advance(FRESH + FEEDBACK_INTERVAL).await;
            assert_eq!(pacer.rate_bytes_s(), INITIAL_RATE);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn baseline_probe_accepts_delayed_previous_rtt_measurements() {
        for (phase_ms, drain_keeps_queuing) in [(0, false), (145, false), (370, false), (245, true)]
        {
            let pacer = TrafficController::automatic();
            let _body = pacer.track_body_for("far");
            pacer.observe_control_from("far", Duration::from_millis(10));
            let period = Duration::from_millis(500);
            tokio::time::advance(Duration::from_millis(phase_ms)).await;
            for counter in 1..=60 {
                pacer.rate_bytes_s();
                let probing = pacer.bucket.lock().unwrap().baseline_probe.is_some();
                if !probing {
                    released(&pacer, "far", if drain_keeps_queuing { 8192 } else { 1024 });
                } else {
                    let (wait, _) =
                        pacer
                            .bucket
                            .lock()
                            .unwrap()
                            .try_send("far", Instant::now(), 128, 2048.0);
                    assert!(wait.is_some(), "probe released Data");
                }
                tokio::time::advance(period).await;
                pacer.observe_link(LinkObservation {
                    source: "far",
                    session: "verified",
                    signed_at_ms: counter * 500 + phase_ms,
                    measurement_age: Duration::from_millis(290),
                    rtt: Duration::from_millis(420),
                    interval: period,
                    payload: LinkPayload::Delta(if drain_keeps_queuing { 1024 } else { 0 }),
                    timing: LinkTiming::default(),
                });
            }
            let minimum = pacer.bucket.lock().unwrap().references[0].minimum;
            let page = pacer.decision_page(None, 0, 512);
            let decisions = page["decisions"].as_array().unwrap();
            assert_eq!(
                minimum,
                Some(Duration::from_millis(if drain_keeps_queuing {
                    10
                } else {
                    420
                }))
            );
            let end = if drain_keeps_queuing {
                "baseline_probe_insufficient_feedback"
            } else {
                "baseline_probe_completed"
            };
            assert!(decisions.iter().any(|event| event["reason"] == end));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn active_path_keeps_its_limit_when_only_its_control_goes_stale() {
        let pacer = TrafficController::automatic();
        let _first = pacer.track_body_for("near");
        let _second = pacer.track_body_for("far");
        pacer.observe_control_from("near", Duration::from_millis(12));
        pacer.observe_control_from("far", Duration::from_millis(420));
        let period = Duration::from_millis(500);
        for counter in 0..24 {
            tokio::join!(pacer.send_to("near", 1024), pacer.send_to("far", 1024));
            tokio::time::advance(period).await;
            pacer.observe_delivery_from("near", 1024, period);
            pacer.observe_delivery_from("far", 1024, period);
            pacer.observe_control_from("near", Duration::from_millis(12));
            if counter < 12 {
                pacer.observe_control_from("far", Duration::from_millis(520));
            }
            if counter == 12 {
                assert!(pacer.bucket.lock().unwrap().references[1].limit.is_some());
            }
        }
        let (limit, released_once) = {
            let bucket = pacer.bucket.lock().unwrap();
            (
                bucket.references[1].limit,
                bucket
                    .references
                    .iter()
                    .all(|path| path.released == 24 * 1024),
            )
        };
        assert!(limit.is_some(), "active unknown path became unbounded");
        assert!(released_once);
    }

    #[tokio::test(start_paused = true)]
    async fn pacing_cursor_checks_epoch_and_retention_before_paging() {
        let controller = TrafficController::automatic();
        let empty = controller.decision_page(None, 0, 2);
        let epoch = empty["epoch"].as_str().unwrap();
        assert_eq!(empty["latest"], 0);
        assert_eq!(empty["gap"], false);
        {
            let mut bucket = controller.bucket.lock().unwrap();
            for _ in 0..DECISION_LIMIT + 3 {
                bucket.record(Instant::now(), INITIAL_RATE, "test", None);
            }
        }
        assert_eq!(controller.decision_page(None, 0, 2)["gap"], true);
        assert_eq!(controller.decision_page(None, 3, 2)["gap"], true);
        let first = controller.decision_page(Some(epoch), 3, 2);
        let second = controller.decision_page(Some(epoch), 5, 2);
        assert_eq!(first["gap"], false);
        assert_eq!(first["oldest"], 4);
        assert_eq!(first["decisions"][0]["seq"], 4);
        assert_eq!(first["decisions"][1]["seq"], 5);
        assert_eq!(second["decisions"][0]["seq"], 6);
        assert_eq!(controller.decision_page(Some(epoch), 3, 2), first);
        assert_eq!(controller.decision_page(Some(epoch), 1000, 2)["gap"], true);

        let restarted = TrafficController::automatic();
        assert_eq!(restarted.decision_page(Some(epoch), 0, 2)["gap"], true);
        {
            let mut bucket = restarted.bucket.lock().unwrap();
            for _ in 0..10 {
                bucket.record(Instant::now(), INITIAL_RATE, "test", None);
            }
        }
        let new_epoch = restarted.decision_page(None, 0, 2);
        let wrong_epoch = restarted.decision_page(Some(epoch), 5, 2);
        assert_ne!(new_epoch["epoch"], first["epoch"]);
        assert_eq!(wrong_epoch["gap"], true);
        assert_eq!(wrong_epoch["decisions"], json!([]));
    }

    #[tokio::test(start_paused = true)]
    async fn automatic_recovers_with_isolated_jitter_on_a_healthy_link() {
        // This virtual link has 600 kB/s available and one background
        // delay spike per two seconds. The Rust controller gets exactly
        // the bytes released into the previous observation interval.
        for delays in [[10, 10, 10, 80], [22, 104, 23, 20], [75, 15, 16, 17]] {
            let pacer = TrafficController::automatic();
            let _body = pacer.track_body();
            let interval = Duration::from_millis(500);
            let mut rates = Vec::new();
            for i in 0..50 {
                let rate = pacer.rate_bytes_s();
                let bytes = rate.min(600_000) / 2;
                released(&pacer, "", bytes);
                tokio::time::advance(interval).await;
                pacer.observe_delivery(bytes, interval);
                pacer.observe_control(Duration::from_millis(delays[i % delays.len()]));
                rates.push(pacer.rate_bytes_s());
            }
            let tail = &rates[10..];
            let average = tail.iter().sum::<u64>() / tail.len() as u64;
            println!(
                "delays={delays:?} tail_mean={average} last={:?}",
                &tail[tail.len() - 8..]
            );
            assert!(average >= 186_414, "average={average}, target=186414 B/s");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_path_relearns_a_stable_increase_in_base_rtt() {
        let pacer = TrafficController::automatic();
        pacer.observe_control_from("worker", Duration::from_millis(10));
        for _ in 0..24 {
            tokio::time::advance(Duration::from_millis(500)).await;
            pacer.observe_control_from("worker", Duration::from_millis(80));
        }
        let bucket = pacer.bucket.lock().unwrap();
        assert_eq!(
            bucket.references[0].minimum,
            Some(Duration::from_millis(80))
        );
        drop(bucket);
        let page = pacer.decision_page(None, 0, 512);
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
    async fn stale_baseline_rechecks_under_a_bounded_quiet_probe() {
        let pacer = TrafficController::automatic();
        let _body = pacer.track_body_for("worker");
        pacer.observe_control_from("worker", Duration::from_millis(10));
        for _ in 0..26 {
            tokio::time::advance(Duration::from_millis(500)).await;
            pacer.observe_control_from("worker", Duration::from_millis(80));
        }
        let page = pacer.decision_page(None, 0, 512);
        let decisions = page["decisions"].as_array().unwrap();
        let start = decisions
            .iter()
            .position(|e| e["reason"] == "baseline_probe_started")
            .unwrap();
        let refreshed = decisions
            .iter()
            .position(|e| e["reason"] == "quiet_probe_baseline_refresh")
            .unwrap();
        assert!(refreshed > start);
        assert_eq!(decisions[refreshed]["baseline_ms"], 80);
        let period = decisions[refreshed]["mono_ms"].as_u64().unwrap()
            - decisions[start]["mono_ms"].as_u64().unwrap();
        assert!((350..=1600).contains(&period));
    }

    #[tokio::test(start_paused = true)]
    async fn two_delivery_slots_share_credit_and_cancel_independently() {
        let clock = Instant::now();
        let budget = TrafficController::automatic();
        let mut workers = Vec::new();
        for (source, delay) in [("slot1", 12), ("slot2", 141)] {
            budget.observe_control_from(source, Duration::from_millis(delay));
            let lane = budget.clone();
            workers.push(tokio::spawn(async move {
                let _active = lane.track_body_for(source);
                for _ in 0..128 {
                    lane.send_to(source, 1024).await;
                }
            }));
        }
        sleep(Duration::from_millis(515)).await;
        let snapshot = || {
            let b = budget.bucket.lock().unwrap();
            let p = &b.references;
            assert_eq!(p.len(), 2);
            assert_eq!(p[0].minimum, Some(Duration::from_millis(12)));
            assert_eq!(p[1].minimum, Some(Duration::from_millis(141)));
            assert_eq!(b.released, p[0].released + p[1].released);
            assert!(
                u128::from(b.released) * 1_000_000
                    <= u128::from(INITIAL_RATE) * clock.elapsed().as_micros()
            );
            [p[0].released, p[1].released]
        };
        let first = snapshot();
        assert!(first.iter().all(|x| *x > 1024));
        let cancelled = workers.pop().unwrap();
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        let stopped = snapshot();
        tokio::time::timeout(Duration::from_secs(3), workers.pop().unwrap())
            .await
            .unwrap()
            .unwrap();
        let end = snapshot();
        assert_eq!(end, [128 * 1024, stopped[1]]);
        println!(
            "two-slot-pacing {}",
            json!({"first":first,"cancelled":stopped,"final":end,"us":clock.elapsed().as_micros()})
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_a_waiting_frame_keeps_other_senders_live() {
        let pacer = TrafficController::automatic();
        let pending = tokio::spawn({
            let p = pacer.clone();
            async move {
                p.send(2048).await;
            }
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(1)).await;
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        assert_eq!(pacer.observation().1, 0);
        tokio::time::timeout(Duration::from_millis(100), pacer.send(1024))
            .await
            .unwrap();
        assert_eq!(pacer.observation().1, 1024);
    }

    #[tokio::test(start_paused = true)]
    async fn sustained_shared_queue_reduces_the_rate_without_relabeling_it() {
        let pacer = TrafficController::automatic();
        pacer.observe_control_from("near", Duration::from_millis(10));
        pacer.observe_control_from("far", Duration::from_millis(300));
        let near = pacer.track_body_for("near");
        let far = pacer.track_body_for("far");
        for _ in 0..8 {
            tokio::time::advance(Duration::from_millis(500)).await;
            pacer.observe_control_from("far", Duration::from_millis(380));
            pacer.observe_control_from("near", Duration::from_millis(80));
        }
        assert_eq!(pacer.rate_bytes_s(), MIN_RATE);
        assert_eq!(
            pacer.bucket.lock().unwrap().references[0].minimum,
            Some(Duration::from_millis(10))
        );
        drop(near);
        drop(far);
        for _ in 0..18 {
            tokio::time::advance(Duration::from_millis(500)).await;
            pacer.observe_control_from("near", Duration::from_millis(80));
        }
        assert_eq!(
            pacer.bucket.lock().unwrap().references[0].minimum,
            Some(Duration::from_millis(80))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fractional_debt_waits_without_spinning_or_minting_credit() {
        let t = TrafficController::automatic();
        let start = Instant::now();
        t.bucket.lock().unwrap().tokens = 1024.0 - 1e-9;
        t.send(1024).await;
        assert!(start.elapsed() >= Duration::from_millis(1));
        assert_eq!(t.bucket.lock().unwrap().released, 1024);
    }

    #[test]
    fn late_timers_keep_bounded_credit_at_both_rates() {
        let rate = 512_000;
        let pacer = TrafficController::with_rates(rate, MAX_AUTO_RATE, Pacing::Automatic);
        let frame = pacer.frame_for(rate);
        let burst = pacer.burst_for(rate);
        assert_eq!((frame, burst), (5120, 10240));
        let mut bucket = pacer.bucket.lock().unwrap();
        let start = bucket.at;
        let late = start + Duration::from_millis(18);
        assert_eq!(bucket.take(late, frame, burst as f64), None);
        assert_eq!(
            bucket.take(late, frame, burst as f64),
            Some(Duration::from_millis(2))
        );
        assert_eq!(
            bucket.take(start + Duration::from_millis(20), frame, burst as f64),
            None
        );
        let late = start + Duration::from_secs(1);
        assert_eq!(bucket.take(late, frame, burst as f64), None);
        assert_eq!(bucket.take(late, frame, burst as f64), None);
        assert_eq!(
            bucket.take(late, frame, burst as f64),
            Some(Duration::from_millis(10))
        );
        let lower = late + Duration::from_millis(2);
        bucket.refill(lower);
        bucket.rate = 56_000;
        let reduced_frame = pacer.frame_for(bucket.rate);
        let reduced_burst = pacer.burst_for(bucket.rate);
        assert_eq!((reduced_frame, reduced_burst), (1024, 2048));
        let later = lower + Duration::from_secs(3);
        assert_eq!(
            bucket.take(later, reduced_frame, reduced_burst as f64),
            None
        );
        assert_eq!(
            bucket.take(later, reduced_frame, reduced_burst as f64),
            None
        );
        assert!(
            bucket
                .take(later, reduced_frame, reduced_burst as f64)
                .is_some()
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

    #[tokio::test(start_paused = true)]
    async fn sustained_queue_on_one_path_does_not_pin_a_healthy_worker() {
        let pacer = TrafficController::automatic();
        let _near = pacer.track_body_for("near");
        let far = pacer.track_body_for("far");
        let interval = Duration::from_millis(500);
        pacer.observe_control_from("near", Duration::from_millis(12));
        pacer.observe_control_from("far", Duration::from_millis(420));
        for i in 0..32 {
            let bytes = pacer.rate_bytes_s().min(600_000) / 2;
            released(&pacer, "near", bytes);
            tokio::time::advance(interval).await;
            pacer.observe_delivery_from("near", bytes, interval);
            pacer.observe_control_from("near", Duration::from_millis(12));
            if i < 16 {
                pacer.observe_control_from("far", Duration::from_millis(520));
            }
            if i == 16 {
                let bucket = pacer.bucket.lock().unwrap();
                assert!(bucket.references[1].limit.is_some());
                assert_eq!(
                    bucket.references[1].minimum,
                    Some(Duration::from_millis(420))
                );
            }
        }
        drop(far);
        assert!(pacer.rate_bytes_s() > 186_414);
        let bucket = pacer.bucket.lock().unwrap();
        assert!(
            bucket.references[1].limit.is_none(),
            "obsolete path throttle"
        );
        assert_eq!(
            bucket.references[0].minimum,
            Some(Duration::from_millis(12))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn current_session_counts_each_paths_bytes_once_after_feedback_gap() {
        let pacer = TrafficController::automatic();
        let _body = pacer.track_body_for("a");
        let _other = pacer.track_body_for("b");
        let send = |source, session, signed_at_ms, total, interval_bytes| {
            pacer.observe_link(LinkObservation {
                source,
                session,
                signed_at_ms,
                payload: LinkPayload::Cumulative {
                    total,
                    interval_bytes,
                },
                measurement_age: Duration::from_millis(25),
                rtt: Duration::from_millis(20),
                interval: Duration::from_millis(500),
                timing: LinkTiming::default(),
            });
        };
        released(&pacer, "a", 80_000);
        send("a", "first", 1, 30_000, 30_000);
        send("b", "other", 2, 80_000, 80_000);
        send("a", "first", 1, 60_000, 30_000); // reordered duplicate timestamp
        send("a", "first", 3, 30_000, 30_000); // duplicate counters
        assert_eq!(pacer.bucket.lock().unwrap().confirmed, 30_000);
        tokio::time::advance(FRESH + Duration::from_millis(20)).await;
        send("a", "first", 4, 40_000, 10_000);
        assert_eq!(pacer.bucket.lock().unwrap().confirmed, 40_000);
        assert_eq!(pacer.rate_bytes_s(), INITIAL_RATE);
        assert_eq!(
            pacer.bucket.lock().unwrap().references[0]
                .delivery
                .as_ref()
                .unwrap()
                .bytes,
            10_000
        );
        // A validated rollover can follow a wall-clock correction. Its first
        // report cannot credit outstanding bytes from the previous session.
        send("a", "second", 1, 5_000, 5_000);
        assert_eq!(pacer.bucket.lock().unwrap().confirmed, 40_000);
        released(&pacer, "a", 10_000);
        send("a", "second", 2, 15_000, 10_000);
        send("a", "second", 3, 14_000, 10_000); // counter regression
        assert_eq!(pacer.bucket.lock().unwrap().confirmed, 50_000);
    }

    #[tokio::test(start_paused = true)]
    async fn unrelated_heartbeat_history_does_not_compete_with_live_control() {
        let mut final_rates = Vec::new();
        for phase in [0, 100, 250, 400] {
            let pacer = TrafficController::automatic();
            let _body = pacer.track_body_for("worker");
            pacer.observe_control_from("worker", Duration::from_millis(20));
            for _ in 0..30 {
                let bytes = pacer.rate_bytes_s().min(600_000) / 2;
                released(&pacer, "worker", bytes);
                tokio::time::advance(Duration::from_millis(phase)).await;
                pacer.observe_tail_from(
                    "worker",
                    Duration::from_millis(20),
                    Duration::from_millis(150),
                );
                tokio::time::advance(Duration::from_millis(500 - phase)).await;
                pacer.observe_delivery_from("worker", bytes, Duration::from_millis(500));
                pacer.observe_control_from("worker", Duration::from_millis(20));
            }
            final_rates.push(pacer.rate_bytes_s());
        }
        assert!(final_rates.iter().all(|rate| *rate > 186_414));
        assert!(
            final_rates.windows(2).all(|pair| pair[0] == pair[1]),
            "{final_rates:?}"
        );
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
