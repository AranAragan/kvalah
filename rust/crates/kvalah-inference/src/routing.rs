use serde::Deserialize;
use std::collections::HashSet;

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Task {
    prompt_tokens: u64,
    output_tokens: u64,
    context: u64,
    required_ram: u64,
    required_vram: u64,
    transfer_bytes: u64,
    activation_bytes: u64,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Endpoint {
    id: String,
    inflight: u32,
    capacity: u32,
    latency_ms: Option<f64>,
    ram: Option<u64>,
    vram: Option<u64>,
    unified: Option<u64>,
    context: Option<u64>,
    prefill: Option<f64>,
    decode: Option<f64>,
    rtt: Option<f64>,
    rtt_p95: Option<f64>,
    mbps: Option<f64>,
    resident: Option<bool>,
    load_ms: Option<f64>,
}
fn positive(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite() && *x > 0.0)
}
impl Endpoint {
    fn fits(&self, t: &Task) -> bool {
        let bytes = t.required_ram.saturating_add(t.required_vram);
        let memory = if let Some(free) = self.unified {
            free >= bytes
        } else {
            self.ram.unwrap_or(0) >= t.required_ram && self.vram.unwrap_or(0) >= t.required_vram
        };
        (1..=64).contains(&self.capacity)
            && self.inflight < self.capacity
            && memory
            && self.context.is_none_or(|n| n >= t.context)
    }
    fn estimate(&self, t: &Task) -> Option<f64> {
        let cold = match self.resident {
            Some(true) => 0.0,
            Some(false) => self.load_ms?,
            None => return None,
        };
        let transfer = t.transfer_bytes.checked_add(t.activation_bytes)?;
        let network = if transfer == 0 || self.id == "local" {
            0.0
        } else {
            transfer as f64 * 8.0 / (positive(self.mbps)? * 1000.0)
        };
        let latency = if self.id != "local" && t.activation_bytes > 0 {
            // A synchronous remote exchange is on the decode critical path.
            // Charge the observed tail per exchange, including the initial one.
            positive(self.rtt_p95)? * (t.output_tokens.max(1) as f64)
        } else {
            self.rtt?
        };
        let prefill = if t.prompt_tokens == 0 {
            0.0
        } else {
            t.prompt_tokens as f64 * 1000.0 / positive(self.prefill)?
        };
        let decode = if t.output_tokens == 0 {
            0.0
        } else {
            t.output_tokens as f64 * 1000.0 / positive(self.decode)?
        };
        Some(
            (cold + latency + network + prefill + decode) * f64::from(self.inflight + 1)
                / f64::from(self.capacity),
        )
    }
    fn fallback(&self) -> f64 {
        f64::from(self.inflight + 1) / f64::from(self.capacity)
            * positive(self.latency_ms).unwrap_or(1000.0)
    }
}
// Mode eligibility is established by the real registry. A configured llama.cpp
// pool remains one endpoint. This decision never creates a pool or transfers a model.
pub fn choose(candidates: Vec<Endpoint>, task: Task) -> Option<String> {
    let mut seen = HashSet::new();
    if candidates.len() > 512
        || candidates
            .iter()
            .any(|c| c.id.is_empty() || !seen.insert(&c.id))
    {
        return None;
    }
    let eligible: Vec<_> = candidates.iter().filter(|c| c.fits(&task)).collect();
    let complete = eligible.iter().all(|c| c.estimate(&task).is_some());
    let score = |c: &Endpoint| {
        if complete {
            c.estimate(&task).unwrap_or(f64::INFINITY)
        } else {
            c.fallback()
        }
    };
    let best = eligible.iter().map(|&c| score(c)).min_by(f64::total_cmp)?;
    if complete && task.activation_bytes > 0 {
        // Resolve near ties in registry order, keeping topology stable across
        // routine measurement jitter. An active pool is never reassigned here.
        eligible.into_iter().find(|c| score(c) <= best * 1.15)
    } else {
        eligible
            .into_iter()
            .min_by(|a, b| score(a).total_cmp(&score(b)))
    }
    .map(|c| c.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(id: &str, tail: f64) -> Endpoint {
        serde_json::from_value(serde_json::json!({
            "id":id,"inflight":0,"capacity":1,"ram":1024,"resident":true,
            "rtt":5.0,"rttP95":tail,"mbps":50.0,"prefill":25.0,"decode":25.0
        }))
        .unwrap()
    }

    #[test]
    fn uses_tail_for_tensor_exchanges_and_preserves_near_ties() {
        let rpc = || Task {
            output_tokens: 32,
            activation_bytes: 8192,
            ..Default::default()
        };
        assert_eq!(
            choose(vec![endpoint("one", 60.0), endpoint("two", 6.0)], rpc()).as_deref(),
            Some("two")
        );
        assert_eq!(
            choose(vec![endpoint("one", 9.0), endpoint("two", 6.0)], rpc()).as_deref(),
            Some("one")
        );
        assert_eq!(
            choose(
                vec![endpoint("one", 60.0), endpoint("two", 6.0)],
                Task::default()
            )
            .as_deref(),
            Some("one")
        );
    }
}
