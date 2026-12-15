//! Pre-enrollment estimate. A forecast never grants execution or changes a
//! signed cohort. Synchronous work keeps three complete logical trajectories.
use super::super::{QWEN, ensure, io, reject};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Backend {
    Cuda,
    Mlx,
    Vulkan,
    Hip,
    Sycl,
    Cpu,
    Other,
}
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Queue,
    Adapter,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeCost {
    pin: String,
    pool: String,
    backend: Backend,
    // Local calibration fingerprint includes device, driver, runtime, model,
    // operation, dtype, batch, length bucket, cache state and policy revision.
    calibration: String,
    current: String,
    verified_ms: u64,
    admitted: bool,
    scope: bool,
    free_bytes: u64,
    reserve_bytes: u64,
    ready_us: u64,
    cold_us: u64,
    missing_bytes: u64,
    bytes_per_second: u64,
    service_us: Vec<u64>,
    nonoverlap_us: u64,
    ack_us: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    version: u32,
    operation: Operation,
    model: String,
    deadline_us: u64,
    nodes: Vec<NodeCost>,
}
#[derive(Serialize, Debug)]
pub struct Choice {
    pub members: Vec<String>,
    pub finish_us: u64,
    pub assigned: Vec<u64>,
    pub excluded: Vec<(String, String)>,
    pub reason: &'static str,
}
fn identifier(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}
fn median(values: &mut [u64]) -> u64 {
    values.sort_unstable();
    values[values.len() / 2]
}
impl NodeCost {
    fn forecast(&self, now_ms: u64) -> Result<(u64, u64), &'static str> {
        if !self.admitted || !self.scope {
            return Err("permission_or_owner");
        }
        if !matches!(self.backend, Backend::Cuda | Backend::Mlx) {
            return Err("operation_not_qualified");
        }
        if !identifier(&self.calibration)
            || self.calibration != self.current
            || now_ms
                .checked_sub(self.verified_ms)
                .is_none_or(|age| age > 86_400_000)
        {
            return Err("calibration_changed");
        }
        if !super::Plan::fits(self.free_bytes, self.reserve_bytes) {
            return Err("physical_pool_reserve");
        }
        if !(3..=64).contains(&self.service_us.len()) || self.service_us.contains(&0) {
            return Err("no_calibration");
        }
        let mut samples = self.service_us.clone();
        let mid = median(&mut samples);
        for t in &mut samples {
            *t = t.abs_diff(mid);
        }
        let per = mid
            .checked_add(median(&mut samples))
            .and_then(|x| x.checked_add(self.nonoverlap_us))
            .and_then(|x| x.checked_add(self.ack_us))
            .ok_or("overflow")?;
        let transfer = if self.missing_bytes == 0 {
            0
        } else {
            if self.bytes_per_second == 0 {
                return Err("unknown_link");
            }
            self.missing_bytes
                .checked_mul(1_000_000)
                .ok_or("overflow")?
                .div_ceil(self.bytes_per_second)
        };
        let ready = self
            .ready_us
            .checked_add(self.cold_us)
            .and_then(|t| t.checked_add(transfer))
            .ok_or("overflow")?;
        Ok((ready, per))
    }
}
impl Request {
    pub fn choose(&self, now_ms: u64, adapter: bool) -> io::Result<Choice> {
        ensure(
            self.version == 1
                && self.model == QWEN
                && adapter == (self.operation == Operation::Adapter)
                && (1..=3).contains(&self.nodes.len())
                && self.deadline_us > 0,
            "invalid forecast",
        )?;
        let mut costs = vec![];
        let mut excluded = vec![];
        let mut available = vec![];
        for (i, n) in self.nodes.iter().enumerate() {
            ensure(
                identifier(&n.pin)
                    && identifier(&n.pool)
                    && !self.nodes[..i].iter().any(|m| n.pin == m.pin),
                "duplicate identity",
            )?;
            let cost = if available
                .iter()
                .any(|&j: &usize| self.nodes[j].pool == n.pool)
            {
                Err("shared_pool")
            } else {
                n.forecast(now_ms)
            };
            match cost {
                Ok(v) => {
                    available.push(i);
                    costs.push(v);
                }
                Err(why) if i != 0 => excluded.push((n.pin.clone(), why.into())),
                Err(_) => return Err(reject("origin ineligible")),
            }
        }
        let mut work = vec![0u64; costs.len()];
        let mut finish = vec![0u64; costs.len()];
        if adapter {
            // The v1 transport admits either one Windows host or a pinned
            // Windows/Windows/Apple triple. No idle peer or zero-work seal.
            let local = costs[0]
                .1
                .checked_mul(36)
                .and_then(|x| x.checked_add(costs[0].0));
            let trio = if costs.len() == 3
                && self.nodes[0].backend == Backend::Cuda
                && self.nodes[1].backend == Backend::Cuda
                && self.nodes[2].backend == Backend::Mlx
            {
                let cold = costs.iter().map(|c| c.0).max().unwrap_or(0);
                costs
                    .iter()
                    .map(|c| c.1)
                    .max()
                    .and_then(|v| v.checked_mul(12))
                    .and_then(|x| x.checked_add(cold))
            } else {
                None
            };
            if let Some(t) = trio.filter(|v| local.is_none_or(|l| *v < l)) {
                work.fill(12);
                finish.fill(t);
            } else {
                work[0] = 36;
                finish[0] = local.ok_or_else(|| reject("overflow"))?;
            }
        } else {
            for _ in 0..super::super::queue01::COUNT {
                let (end, j) = costs
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (ready, per))| {
                        finish[i].max(*ready).checked_add(*per).map(|v| (v, i))
                    })
                    .min()
                    .ok_or_else(|| reject("overflow"))?;
                finish[j] = end;
                work[j] += 1;
            }
        }
        let finish_us = finish
            .into_iter()
            .max()
            .ok_or_else(|| reject("no eligible node"))?;
        ensure(finish_us <= self.deadline_us, "no feasible deadline")?;
        let mut members = vec![];
        let mut assigned = vec![];
        for (count, i) in work.into_iter().zip(available) {
            let pin = self.nodes[i].pin.clone();
            if count > 0 {
                members.push(pin);
                assigned.push(count);
            } else {
                excluded.push((pin, "later_finish".into()));
            }
        }
        Ok(Choice {
            members,
            finish_us,
            assigned,
            excluded,
            reason: if adapter {
                "synchronous_critical_path"
            } else {
                "earliest_finish"
            },
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn cost(name: &str, backend: Backend, speed: u64) -> NodeCost {
        NodeCost {
            pin: name.repeat(64),
            pool: name.repeat(64),
            backend,
            calibration: "a".repeat(64),
            current: "a".repeat(64),
            verified_ms: 100,
            admitted: true,
            scope: true,
            free_bytes: 4 << 30,
            reserve_bytes: 1 << 30,
            ready_us: 0,
            cold_us: 0,
            missing_bytes: 0,
            bytes_per_second: 0,
            service_us: vec![speed; 5],
            nonoverlap_us: 0,
            ack_us: 0,
        }
    }
    fn request() -> Request {
        Request {
            version: 1,
            operation: Operation::Queue,
            model: QWEN.into(),
            deadline_us: 100_000,
            nodes: vec![
                cost("a", Backend::Cuda, 10),
                cost("b", Backend::Cuda, 15),
                cost("c", Backend::Mlx, 100),
            ],
        }
    }
    #[test]
    fn topology_is_selected_before_signing() {
        let mut p = request();
        let plan = p.choose(101, false).unwrap();
        assert_eq!(plan.assigned.iter().sum::<u64>(), 21);
        p.operation = Operation::Adapter;
        assert_eq!(p.choose(101, true).unwrap().assigned, [36]);
        p.nodes[2].service_us = vec![12; 5];
        assert_eq!(p.choose(101, true).unwrap().assigned, [12, 12, 12]);
        p.nodes[1].ready_us = u64::MAX;
        assert_eq!(p.choose(101, true).unwrap().assigned, [36]);
        p.nodes[0].current = "changed".into();
        assert!(p.choose(101, true).is_err());
    }
    #[test]
    fn unsupported_hardware_is_not_cpu_fallback() {
        for api in [
            Backend::Vulkan,
            Backend::Hip,
            Backend::Sycl,
            Backend::Cpu,
            Backend::Other,
        ] {
            let mut p = request();
            p.nodes[1].backend = api;
            p.nodes[2].pool = p.nodes[0].pool.clone();
            let plan = p.choose(101, false).unwrap();
            assert_eq!(plan.assigned, [21]);
            assert_eq!(plan.excluded[0].1, "operation_not_qualified");
            assert_eq!(plan.excluded[1].1, "shared_pool");
            assert!(p.choose(100_000_000, false).is_err());
        }
    }
}
