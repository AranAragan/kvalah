use std::sync::Mutex;
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Clock(Mutex<Option<Estimate>>);

#[derive(Clone, Copy)]
struct Estimate {
    received: Instant,
    server_at_receive_ms: u64,
    uncertainty_ms: u64,
}

impl Estimate {
    fn age(self, now: Instant) -> u64 {
        now.saturating_duration_since(self.received).as_millis() as u64
    }

    fn uncertainty(self, now: Instant) -> u64 {
        // Allow drift of 100 ppm between observations.
        self.uncertainty_ms
            .saturating_add(self.age(now).div_ceil(10_000))
    }

    fn server_now(self, now: Instant) -> u64 {
        self.server_at_receive_ms.saturating_add(self.age(now))
    }
}

impl Clock {
    pub(super) fn reset(&self) {
        *self.0.lock().unwrap() = None;
    }

    pub(super) fn observe(&self, server_ms: u64, sent: Instant, received: Instant) {
        let half_rtt = (received.saturating_duration_since(sent).as_millis() as u64).div_ceil(2);
        let candidate = Estimate {
            received,
            server_at_receive_ms: server_ms.saturating_add(half_rtt),
            uncertainty_ms: half_rtt.saturating_add(1),
        };
        let mut current = self.0.lock().unwrap();
        if current.is_none_or(|old| {
            received >= old.received
                && (candidate.uncertainty_ms <= old.uncertainty(received)
                    || old.age(received) >= 30_000 && half_rtt <= 1250
                    || half_rtt <= 1250
                        && old
                            .server_now(received)
                            .abs_diff(candidate.server_at_receive_ms)
                            > old
                                .uncertainty(received)
                                .saturating_add(candidate.uncertainty_ms))
        }) {
            *current = Some(candidate);
        }
    }

    pub(super) fn now(&self, now: Instant) -> Option<u64> {
        self.0.lock().unwrap().map(|sample| sample.server_now(now))
    }

    pub(super) fn quality(&self) -> Option<(u64, u64)> {
        let now = Instant::now();
        self.0
            .lock()
            .unwrap()
            .map(|sample| (sample.age(now), sample.uncertainty(now)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn warm_probe_replaces_the_biased_cold_bootstrap_without_new_requests() {
        let clock = Clock::default();
        let start = Instant::now();
        let cold = start + Duration::from_millis(7100);
        clock.observe(10_007_000, start, cold);
        assert_eq!(clock.now(cold), Some(10_010_550));
        let probe_end = cold + Duration::from_millis(20);
        clock.observe(10_007_110, cold, probe_end);
        let next = probe_end + Duration::from_millis(400);
        assert_eq!(clock.now(next), Some(10_007_520));
        assert_eq!(10_007_530 - clock.now(next).unwrap() + 400, 410);
    }

    #[test]
    fn a_delayed_probe_cannot_displace_a_fresh_better_anchor() {
        let clock = Clock::default();
        let start = Instant::now();
        let warm = start + Duration::from_millis(20);
        clock.observe(80_010, start, warm);
        let delayed = warm + Duration::from_secs(8);
        clock.observe(88_015, warm, delayed);
        assert_eq!(clock.now(delayed), Some(88_020));
        let corrected = delayed + Duration::from_millis(20);
        clock.observe(65_000, delayed, corrected);
        assert_eq!(clock.now(corrected), Some(65_010));
        // A probe that started before the correction must not restore it.
        clock.observe(88_019, delayed, corrected - Duration::from_millis(1));
        assert_eq!(clock.now(corrected), Some(65_010));
        clock.reset();
        assert_eq!(clock.now(corrected), None);
        clock.observe(140_000, corrected, corrected + Duration::from_secs(8));
        assert_eq!(clock.now(corrected + Duration::from_secs(8)), Some(144_000));
    }
}
