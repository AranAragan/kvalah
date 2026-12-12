//! Opt-in aggregate wall times. No paths, payloads, keys or identifiers.
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Default)]
pub(crate) struct Timings {
    pub walk: AtomicU64,
    pub paths: AtomicU64,
    pub read: AtomicU64,
    pub filter: AtomicU64,
    pub digest: AtomicU64,
    pub parser: AtomicU64,
    pub graph: AtomicU64,
    pub batches: AtomicU64,
    pub sequential: bool,
}

pub(crate) struct Sample<'a>(Option<(&'a AtomicU64, Instant)>);

impl Drop for Sample<'_> {
    fn drop(&mut self) {
        if let Some((counter, start)) = self.0 {
            counter.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }
}

impl crate::Control {
    pub(crate) fn measure(&self, field: fn(&Timings) -> &AtomicU64) -> Sample<'_> {
        Sample(self.timings.as_ref().map(|v| (field(v), Instant::now())))
    }

    pub fn stage_nanos(&self) -> Option<serde_json::Value> {
        let s = self.timings.as_ref()?;
        Some(
            serde_json::json!({"walk":s.walk.load(Ordering::Relaxed),"paths":s.paths.load(Ordering::Relaxed),
            "read":s.read.load(Ordering::Relaxed),"filter":s.filter.load(Ordering::Relaxed),
            "sha256":s.digest.load(Ordering::Relaxed),"parser":s.parser.load(Ordering::Relaxed),
            "graph":s.graph.load(Ordering::Relaxed),"parallelBatches":s.batches.load(Ordering::Relaxed)}),
        )
    }
}
