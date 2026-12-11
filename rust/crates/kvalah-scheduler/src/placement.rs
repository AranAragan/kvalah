use kvalah_core::{DeviceId, Sha256Digest};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Candidate {
    pub device: DeviceId,
    pub group: String,
    pub runtime: String,
    pub remaining_traffic: u64,
    pub free_disk: u64,
    pub cached: HashSet<Sha256Digest>,
    pub resident: Option<Sha256Digest>,
    pub tokens_per_s: f64,
    pub duty_pct: u8,
    pub bytes_per_s: f64,
    pub rtt_ms: f64,
    pub cold_start_s: f64,
    pub recent_failures: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlacementJob {
    pub id: String,
    pub priority: i32,
    pub enqueued_at: u64,
    pub device: Option<DeviceId>,
    pub excluded: HashSet<DeviceId>,
    pub group: Option<String>,
    pub runtimes: Vec<String>,
    pub backbone: Option<Sha256Digest>,
    pub tokens: u64,
    pub artifacts: Vec<(Sha256Digest, u64)>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Placement {
    pub task: String,
    pub device: DeviceId,
    pub group: String,
    pub seconds: f64,
    pub bytes: u64,
}

/// Ranking over already admitted candidates. One reservation per device per batch.
/// Aging is bounded so a priority difference greater than eight stays decisive.
pub fn schedule(jobs: &[PlacementJob], candidates: &[Candidate], now: u64) -> Vec<Placement> {
    let mut candidates_by_id = HashMap::new();
    let mut duplicates = HashSet::new();
    for candidate in candidates {
        if candidates_by_id
            .insert(&candidate.device, candidate)
            .is_some()
        {
            duplicates.insert(&candidate.device);
        }
    }
    for id in duplicates {
        candidates_by_id.remove(id);
    }
    let priority = |job: &PlacementJob| {
        i64::from(job.priority) + (now.saturating_sub(job.enqueued_at) / 60_000).min(8) as i64
    };
    let mut ordered = jobs.iter().collect::<Vec<_>>();
    ordered.sort_unstable_by(|a, b| priority(b).cmp(&priority(a)).then_with(|| a.id.cmp(&b.id)));
    let mut result = Vec::new();
    let mut used_jobs = HashSet::new();
    for job in ordered {
        if !used_jobs.insert(&job.id) {
            continue;
        }
        let best = candidates_by_id
            .values()
            .filter_map(|candidate| match_candidate(job, candidate))
            .min_by(|a, b| {
                a.seconds
                    .total_cmp(&b.seconds)
                    .then_with(|| a.device.cmp(&b.device))
            });
        if let Some(best) = best {
            candidates_by_id.remove(&best.device);
            result.push(best);
        }
    }
    result
}

fn match_candidate(job: &PlacementJob, c: &Candidate) -> Option<Placement> {
    if job.device.as_ref().is_some_and(|id| id != &c.device)
        || job.excluded.contains(&c.device)
        || job.group.as_ref().is_some_and(|group| group != &c.group)
        || !job.runtimes.contains(&c.runtime)
        || !(1..=100).contains(&c.duty_pct)
        || [c.tokens_per_s, c.bytes_per_s, c.rtt_ms, c.cold_start_s]
            .into_iter()
            .any(|v| !v.is_finite() || v < 0.0)
    {
        return None;
    }
    let bytes = job
        .artifacts
        .iter()
        .filter(|(hash, _)| !c.cached.contains(hash))
        .try_fold(0_u64, |sum, (_, bytes)| sum.checked_add(*bytes))?;
    if c.remaining_traffic < bytes || c.free_disk < bytes {
        return None;
    }
    let token_rate = if c.tokens_per_s > 0.0 {
        c.tokens_per_s
    } else {
        1.0
    };
    let transfer = bytes as f64 / c.bytes_per_s.max(1.0) + c.rtt_ms / 1000.0;
    let compute = job.tokens as f64 / (token_rate * (f64::from(c.duty_pct) / 100.0)).max(0.01);
    let cold = if job.backbone == c.resident {
        0.0
    } else {
        c.cold_start_s
    };
    Some(Placement {
        task: job.id.clone(),
        device: c.device.clone(),
        group: c.group.clone(),
        seconds: transfer + compute + cold + f64::from(c.recent_failures.min(20)),
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_duty_beats_higher_raw_rate_for_finish_time() {
        let candidate = |device: &str, tokens_per_s, duty_pct| Candidate {
            device: device.parse().unwrap(),
            group: "group".into(),
            runtime: "cuda-nf4".into(),
            remaining_traffic: 1024,
            free_disk: 1024,
            cached: HashSet::new(),
            resident: None,
            tokens_per_s,
            duty_pct,
            bytes_per_s: 1024.0,
            rtt_ms: 0.0,
            cold_start_s: 0.0,
            recent_failures: 0,
        };
        let task = PlacementJob {
            id: "training".into(),
            priority: 1,
            enqueued_at: 0,
            device: None,
            excluded: HashSet::new(),
            group: None,
            runtimes: vec!["cuda-nf4".into()],
            backbone: None,
            tokens: 100,
            artifacts: Vec::new(),
        };
        let result = schedule(
            &[task],
            &[
                candidate("fast-raw", 100.0, 5),
                candidate("fast-effective", 20.0, 100),
            ],
            0,
        );
        assert_eq!(result[0].device.as_str(), "fast-effective");
        assert_eq!(result[0].seconds, 5.0);
    }
}
