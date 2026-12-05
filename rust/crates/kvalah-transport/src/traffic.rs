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
const MAX_AUTO_RATE: u64 = 25_000_000;
const FRESH: Duration = Duration::from_secs(3);
const BASELINE_AGE: Duration = Duration::from_secs(6);
const PATH_RETENTION: Duration = Duration::from_secs(60);
const PATH_LIMIT: usize = 16;
const DECISION_LIMIT: usize = 512;
const CONTROL_WINDOW: usize = 4;
const QUIET_QUEUE: Duration = Duration::from_millis(30);
const BUSY_QUEUE: Duration = Duration::from_millis(65);
const BASELINE_PROBE: Duration = Duration::from_millis(1600);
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
    limit: Option<u64>,
    tokens: f64,
    updated_at: Instant,
    unloaded: Option<UnloadedRtt>,
}

struct UnloadedRtt {
    since: Instant,
    minimum: Duration,
    minimum_at: Instant,
}

struct BaselineProbe {
    start: Instant,
}

pub(crate) struct TransferActivity {
    bucket: Arc<Mutex<Bucket>>,
    source: String,
}

impl Drop for TransferActivity {
    fn drop(&mut self) {
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        bucket.bodies -= 1;
        if let Some(path) = bucket
            .references
            .iter_mut()
            .find(|p| p.source == self.source)
        {
            path.bodies = path.bodies.saturating_sub(1);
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
            })),
            sending: Arc::new(tokio::sync::Mutex::new(())),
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

    /// Read the bounded decision window. A cursor outside it must be reported as a gap.
    pub fn decision_page(&self, after: u64) -> Value {
        let mut bucket = self.bucket.lock().expect("traffic bucket");
        if self.is_automatic() {
            bucket.advance(Instant::now(), self.ceiling);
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
            sleep(wait).await;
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
        let mut samples = [Duration::ZERO; CONTROL_WINDOW];
        let mut count = 0;
        for (_, value) in self.recent.iter().filter(|(at, _)| now - *at <= FRESH) {
            samples[count] = value.saturating_sub(baseline);
            count += 1;
        }
        if count < 3 {
            return None;
        }
        samples[..count].sort_unstable();
        // The lower median of four samples requires three inflated RTTs.
        Some(samples[(count - 1) / 2])
    }

    fn loaded(&self, now: Instant) -> bool {
        self.bodies != 0 || self.last_data_at.is_some_and(|at| now - at <= FRESH)
    }

    fn update_limit(&mut self, limit: Option<u64>, now: Instant) {
        if self.limit != limit {
            self.tokens = 0.0;
            self.updated_at = now;
            self.limit = limit;
        }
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
        let path = &mut self.references[index];
        if sample.measurement_age > FRESH || sample.rtt > Duration::from_millis(2500) {
            self.record(now, self.rate, "link_measurement_stale", Some(index));
            return false;
        }
        let new_session = path
            .session
            .as_deref()
            .is_some_and(|value| value != sample.session);
        let counter_reversed = !new_session
            && matches!(sample.payload, LinkPayload::Cumulative { total, .. }
                if path.received_total.is_some_and(|before| total < before));
        if path
            .signed_at_ms
            .is_some_and(|at| sample.signed_at_ms <= at)
            || counter_reversed
        {
            self.record(now, self.rate, "link_out_of_order", Some(index));
            return false;
        }
        if new_session {
            self.reported = self.reported.saturating_add(path.released - path.reported);
            path.reset(now);
        }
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
        path.delivery = Some(Delivery {
            at: now,
            rate: (u128::from(credited) * 1000 / interval.as_millis()) as u64,
            bytes: credited,
            interval,
        });
    }

    fn control(&mut self, index: usize, rtt: Duration, age: Duration, now: Instant) {
        let measured_at = now - age;
        let probe_window = self.baseline_probe.as_ref().and_then(|probe| {
            (measured_at.checked_sub(rtt)? >= probe.start + PROBE_DRAIN).then_some(probe.start)
        });
        let unloaded = self.bodies == 0 && self.last_data_at.is_none_or(|at| now - at >= FRESH);
        let path = &mut self.references[index];
        if now - path.seen_at > FRESH {
            path.unloaded = None;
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
        }) {
            path.unloaded = None;
        }
        let clean = path.unloaded.get_or_insert(UnloadedRtt {
            since: measured_at,
            minimum: rtt,
            minimum_at: measured_at,
        });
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
            .is_some_and(|probe| now - probe.start >= BASELINE_PROBE)
        {
            self.baseline_probe = None;
            self.at = now;
            self.tokens = 0.0;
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
            if !active || now - path.measured_at > FRESH {
                path.update_limit(None, now);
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
        let mut path_changed = None;
        for (index, path) in self.references.iter_mut().enumerate() {
            if !updated_paths[index] || !path.loaded(now) || now - path.measured_at > FRESH {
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
            if path.limit != limit {
                path_changed = Some(index);
                path.update_limit(limit, now);
            }
        }
        if before != self.rate || before_reason != self.rate_reason || decision_source.is_some() {
            self.record(now, before, self.rate_reason, decision_source);
        }
        if let Some(index) = path_changed {
            self.record(now, self.rate, "path_limit_changed", Some(index));
        }

        if let Some(index) = suspect
            && (fresh == 1 || busy == fresh)
            && self
                .last_probe_at
                .is_none_or(|at| now - at >= Duration::from_secs(15))
        {
            self.baseline_probe = Some(BaselineProbe { start: now });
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
            return (Some(BASELINE_PROBE - (now - probe.start)), true);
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
    async fn stale_baseline_rechecks_under_a_bounded_quiet_probe() {
        let pacer = TrafficController::automatic();
        let _body = pacer.track_body_for("worker");
        pacer.observe_control_from("worker", Duration::from_millis(10));
        for _ in 0..26 {
            tokio::time::advance(Duration::from_millis(500)).await;
            pacer.observe_control_from("worker", Duration::from_millis(80));
        }
        let page = pacer.decision_page(0);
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
        send("a", "second", 5, 5_000, 5_000);
        send("a", "first", 4, 50_000, 10_000);
        assert_eq!(pacer.bucket.lock().unwrap().confirmed, 40_000);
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
