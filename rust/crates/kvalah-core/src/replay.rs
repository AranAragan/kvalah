use crate::{
    AssignmentId, Clock, ErrorCode, IdSource, KvalahError, MonotonicMillis, Result, RoundId,
    Timestamp,
};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy)]
pub struct ReplayClock {
    utc: Timestamp,
    monotonic: MonotonicMillis,
}

impl ReplayClock {
    pub const fn new(utc: Timestamp, monotonic: MonotonicMillis) -> Self {
        Self { utc, monotonic }
    }

    pub fn advance_to(&mut self, utc: Timestamp, monotonic: MonotonicMillis) -> Result<()> {
        monotonic.elapsed_since(self.monotonic)?;
        self.utc = utc;
        self.monotonic = monotonic;
        Ok(())
    }
}

impl Clock for ReplayClock {
    fn utc_millis(&self) -> Timestamp {
        self.utc
    }

    fn monotonic_millis(&self) -> MonotonicMillis {
        self.monotonic
    }
}

#[derive(Debug, Clone)]
pub struct ReplayIds {
    assignments: VecDeque<AssignmentId>,
    rounds: VecDeque<RoundId>,
}

impl ReplayIds {
    pub fn new(
        assignments: impl IntoIterator<Item = AssignmentId>,
        rounds: impl IntoIterator<Item = RoundId>,
    ) -> Self {
        Self {
            assignments: assignments.into_iter().collect(),
            rounds: rounds.into_iter().collect(),
        }
    }
}

impl IdSource for ReplayIds {
    fn next_assignment(&mut self) -> Result<AssignmentId> {
        self.assignments.pop_front().ok_or_else(|| {
            KvalahError::new(ErrorCode::InvalidSchema, "replay assignment IDs exhausted")
        })
    }

    fn next_round(&mut self) -> Result<RoundId> {
        self.rounds
            .pop_front()
            .ok_or_else(|| KvalahError::new(ErrorCode::InvalidSchema, "replay round IDs exhausted"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_wall_clock_adjustment_and_ids_deterministically() {
        let utc = |ms| Timestamp::try_from(ms).unwrap();
        let mut clock = ReplayClock::new(utc(999), MonotonicMillis(5));
        clock.advance_to(utc(900), MonotonicMillis(7)).unwrap();
        assert_eq!(clock.utc_millis(), utc(900));
        assert!(clock.advance_to(utc(950), MonotonicMillis(6)).is_err());
        assert_eq!(clock.utc_millis(), utc(900));
        assert_eq!(clock.monotonic_millis(), MonotonicMillis(7));

        let ids = ReplayIds::new(
            [
                "assignment-1".parse().unwrap(),
                "assignment-2".parse().unwrap(),
            ],
            ["round-1".parse().unwrap()],
        );
        let mut another = ids.clone();
        let mut first = ids;
        assert_eq!(first.next_round().unwrap(), another.next_round().unwrap());
        for _ in 0..2 {
            assert_eq!(
                first.next_assignment().unwrap(),
                another.next_assignment().unwrap()
            );
        }
        assert!(first.next_round().is_err());
        assert!(first.next_assignment().is_err());
    }
}
