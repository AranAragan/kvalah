use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default)]
pub struct NetworkQuality {
    pub age_ms: u64,
    pub samples: usize,
    pub rtt_p95_ms: Option<u64>,
    pub rtt_p99_ms: Option<u64>,
    pub jitter_p95_ms: Option<u64>,
    pub goodput_bytes_s: Option<u64>,
    pub interrupted: u64,
    pub retries: u64,
    pub parts: u64,
    pub recovery_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkUse {
    DistributedInference,
    LocalTraining,
    DistributedTraining,
    Evaluation,
    BackgroundTransfer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkFit {
    Usable,
    Defer,
    Unknown,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct NetworkEstimate {
    pub fit: NetworkFit,
    pub transfer_ms: Option<u64>,
}

impl NetworkQuality {
    /// Used only when preparing a new layout. A confirmed grant always keeps
    /// its original hashes and boundaries.
    pub fn preferred_part_bytes(self) -> u64 {
        self.measured_part_bytes().unwrap_or(4 << 20)
    }

    pub fn measured_part_bytes(self) -> Option<u64> {
        if self.age_ms >= crate::admission::HEARTBEAT_LIMIT_MS || self.samples < 5 || self.parts < 3
        {
            return None;
        }
        let p95 = self.rtt_p95_ms?;
        if !self
            .rtt_p99_ms
            .is_some_and(|tail| (p95..=5000).contains(&tail))
        {
            return None;
        }
        let latency_cap = match p95 {
            0..=199 => 4 << 20,
            200..=799 => 1 << 20,
            _ => 512 << 10,
        };
        let paced_cap = self
            .goodput_bytes_s
            .filter(|rate| *rate > 0)
            .map_or(4 << 20, |rate| rate.saturating_mul(8));
        Some(
            [4 << 20, 2 << 20, 1 << 20, 512 << 10, 256 << 10]
                .into_iter()
                .find(|&width| width <= latency_cap.min(paced_cap))
                .unwrap_or(256 << 10),
        )
    }

    /// Defer a new bulk assignment only when several successful parts support
    /// an estimate above twice the remaining budget. A marginal or unknown
    /// path does not override resource admission, and active leases stay put.
    pub fn cannot_finish(self, workload: NetworkUse, bytes: u64, time_budget_ms: u64) -> bool {
        self.samples >= 8
            && self.parts >= 3
            && self
                .estimate(workload, bytes, time_budget_ms.saturating_mul(2))
                .fit
                == NetworkFit::Defer
    }

    /// Network advice for a previously admitted resource profile. The caller
    /// provides uncached signed bytes and the available transfer budget.
    pub fn estimate(
        self,
        workload: NetworkUse,
        bytes: u64,
        time_budget_ms: u64,
    ) -> NetworkEstimate {
        use NetworkFit::{Defer, Unknown, Usable};
        let estimate = |fit, transfer_ms| NetworkEstimate { fit, transfer_ms };
        if bytes == 0 && workload == NetworkUse::LocalTraining {
            return estimate(Usable, Some(0));
        }
        if self.age_ms >= crate::admission::HEARTBEAT_LIMIT_MS || self.samples < 5 {
            return estimate(Unknown, None);
        }
        let (Some(p95), Some(p99), Some(jitter)) =
            (self.rtt_p95_ms, self.rtt_p99_ms, self.jitter_p95_ms)
        else {
            return estimate(Unknown, None);
        };
        if p95 > p99 {
            return estimate(Unknown, None);
        }
        let observations = self.parts.saturating_add(self.interrupted);
        // Synchronous RPC is sensitive to tail latency. Local workloads can
        // continue with the current runtime after a separate resource check.
        if workload == NetworkUse::DistributedInference
            && (p95 > 100
                || p99 > 250
                || jitter > 30
                || (observations >= 5 && self.interrupted.saturating_mul(20) > observations))
        {
            return estimate(Defer, None);
        }
        if bytes == 0 {
            return estimate(Usable, Some(0));
        }
        let Some(rate) = self.goodput_bytes_s.filter(|&v| v > 0) else {
            return estimate(Unknown, None);
        };
        let chunks = bytes.div_ceil(4 * 1024 * 1024);
        let data = (u128::from(bytes) * 1000).div_ceil(u128::from(rate));
        let retry_ms = self
            .recovery_ms
            .unwrap_or(p99.saturating_mul(2))
            .min(120_000);
        let retry_cost = u128::from(chunks)
            * u128::from(retry_ms)
            * u128::from(self.retries.min(observations).min(64))
            / u128::from(observations.max(1));
        let total = u64::try_from(data + u128::from(chunks) * u128::from(p95) + retry_cost)
            .unwrap_or(u64::MAX);
        estimate(
            if total <= time_budget_ms {
                Usable
            } else {
                Defer
            },
            Some(total),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_high_latency_selects_smaller_future_parts() {
        let mut observation = NetworkQuality {
            age_ms: 30,
            samples: 8,
            parts: 3,
            rtt_p95_ms: Some(970),
            rtt_p99_ms: Some(1050),
            goodput_bytes_s: Some(128_000),
            ..NetworkQuality::default()
        };
        assert_eq!(observation.preferred_part_bytes(), 512 << 10);
        observation.age_ms = crate::admission::HEARTBEAT_LIMIT_MS;
        assert_eq!(observation.preferred_part_bytes(), 4 << 20);
    }

    #[test]
    fn defers_bulk_only_on_sustained_large_overrun() {
        let mut path = NetworkQuality {
            samples: 8,
            parts: 3,
            rtt_p95_ms: Some(800),
            rtt_p99_ms: Some(1200),
            jitter_p95_ms: Some(400),
            goodput_bytes_s: Some(64 * 1024),
            ..NetworkQuality::default()
        };
        assert!(path.cannot_finish(NetworkUse::Evaluation, 64 << 20, 300_000));
        assert!(!path.cannot_finish(NetworkUse::Evaluation, 64 << 20, 700_000));
        assert!(!path.cannot_finish(NetworkUse::LocalTraining, 0, 10));
        path.samples = 7;
        assert!(!path.cannot_finish(NetworkUse::Evaluation, 64 << 20, 300_000));
    }

    #[test]
    fn slow_reachable_worker_can_accept_local_and_batch_work() {
        let quality = NetworkQuality {
            age_ms: 100,
            samples: 32,
            rtt_p95_ms: Some(400),
            rtt_p99_ms: Some(900),
            jitter_p95_ms: Some(75),
            goodput_bytes_s: Some(512 * 1024),
            parts: 125,
            retries: 4,
            interrupted: 4,
            recovery_ms: Some(3_000),
        };
        assert_eq!(
            quality
                .estimate(NetworkUse::DistributedInference, 0, 1_000)
                .fit,
            NetworkFit::Defer
        );
        assert_eq!(
            quality.estimate(NetworkUse::LocalTraining, 0, 10).fit,
            NetworkFit::Usable
        );
        for work in [
            NetworkUse::DistributedTraining,
            NetworkUse::Evaluation,
            NetworkUse::BackgroundTransfer,
        ] {
            assert_eq!(
                quality.estimate(work, 4 * 1024 * 1024, 60_000).fit,
                NetworkFit::Usable
            );
            assert_eq!(
                quality.estimate(work, 4 * 1024 * 1024, 6_000).fit,
                NetworkFit::Defer
            );
        }
        assert_eq!(
            NetworkQuality {
                age_ms: 30_000,
                ..quality
            }
            .estimate(NetworkUse::DistributedInference, 0, 1_000)
            .fit,
            NetworkFit::Unknown
        );
    }

    #[test]
    fn unknown_zero_rate_and_overflow_do_not_rank_as_fast() {
        let quality = NetworkQuality {
            age_ms: 100,
            samples: 16,
            rtt_p95_ms: Some(120),
            rtt_p99_ms: Some(220),
            jitter_p95_ms: Some(10),
            goodput_bytes_s: Some(0),
            ..Default::default()
        };
        assert_eq!(
            quality.estimate(NetworkUse::Evaluation, 32, 200).fit,
            NetworkFit::Unknown
        );
        let slow = NetworkQuality {
            goodput_bytes_s: Some(1),
            ..quality
        };
        assert_eq!(
            slow.estimate(NetworkUse::BackgroundTransfer, u64::MAX, 30)
                .fit,
            NetworkFit::Defer
        );
    }
}
