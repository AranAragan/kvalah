use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

type Intervals = Arc<Mutex<Vec<(&'static str, u64)>>>;

#[derive(Clone, Default)]
pub(super) struct TurnProfile(Option<Intervals>);

impl TurnProfile {
    pub(super) fn enabled() -> Self {
        Self(
            (std::env::var("KVALAH_B09_PROFILE").as_deref() == Ok("1"))
                .then(|| Arc::new(Mutex::new(Vec::new()))),
        )
    }

    pub(super) fn now(&self) -> Option<Instant> {
        self.0.as_ref().map(|_| Instant::now())
    }

    pub(super) fn finished(&self, name: &'static str, start: Option<Instant>) {
        if let Some((records, start)) = self.0.as_ref().zip(start) {
            let elapsed = start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            records.lock().expect("turn profiler").push((name, elapsed));
        }
    }

    pub(super) fn report(&self) {
        if let Some(records) = &self.0 {
            eprintln!(
                "{}",
                json!({"event":"b09_phases","owner":"rust","intervals_us":*records.lock().expect("turn profiler")})
            );
        }
    }
}
