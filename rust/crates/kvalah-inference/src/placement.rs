//! Bounded layer placement for a pre-authorized, ordered pipeline.
//! This is a planning API. A plan cannot start an engine or convey consent.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub type Digest32 = [u8; 32];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tensor {
    pub name: String,
    pub layer: usize,
    pub bytes: u64,
    pub digest: Digest32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub architecture: String,
    pub quantization: String,
    pub model: Digest32,
    pub layers: usize,
    /// Embeddings and output weights are charged to their owning end layers.
    pub tensors: Vec<Tensor>,
    pub total_bytes: u64,
    pub context: u32,
    pub batch: u32,
    pub kv_bytes_per_layer_token: u64,
    pub activation_bytes_per_token: u64,
    pub temporary_bytes: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Backend {
    Cpu,
    Cuda,
    Metal,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    /// Stable host and pool identity. Unified memory is a single pool.
    pub pool: Digest32,
    pub runtime: Digest32,
    pub backend: Backend,
    /// Digest of a previously tested engine, architecture and transport combination.
    pub compatibility: Digest32,
    pub architecture: String,
    pub quantization: String,
    pub online: bool,
    pub total: u64,
    pub available: u64,
    pub reserve: u64,
    pub overhead: u64,
    pub fragmentation: u64,
    pub layer_us: u64,
    /// Measurements for the edge from the previous device, zero on the first stage.
    pub incoming_bytes_s: u64,
    pub latency_us: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Stage {
    pub pool: Digest32,
    pub runtime: Digest32,
    pub backend: Backend,
    pub start: usize,
    pub end_exclusive: usize,
    pub tensors: Vec<usize>,
    pub weights: u64,
    pub kv: u64,
    pub required: u64,
    pub incoming_bytes_per_step: u64,
    pub transfer_us: u64,
    pub estimated_us: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Plan {
    pub model: Digest32,
    pub contract: Digest32,
    pub stages: Vec<Stage>,
    pub pipeline_period_us: u64,
    pub first_step_us: u64,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Refusal {
    Invalid,
    Incompatible,
    Overflow,
    Capacity,
    Stale,
}

fn add(a: u64, b: u64) -> Result<u64, Refusal> {
    a.checked_add(b).ok_or(Refusal::Overflow)
}
fn mul(a: u64, b: u64) -> Result<u64, Refusal> {
    a.checked_mul(b).ok_or(Refusal::Overflow)
}

/// Minimize the slowest stage for this ordering. Reordering the peers would
/// invalidate the pairwise network measurements. Never infer an unmeasured edge.
pub fn plan(m: &Model, devices: &[Device]) -> Result<Plan, Refusal> {
    use Refusal::*;
    if !(1..=512).contains(&m.layers)
        || devices.is_empty()
        || devices.len() > m.layers.min(16)
        || m.model == [0; 32]
        || m.architecture.is_empty()
        || m.quantization.is_empty()
        || m.architecture.len() > 128
        || m.quantization.len() > 128
        || m.tensors.len() > 65536
        || !(1..=1_048_576).contains(&m.context)
        || !(1..=4096).contains(&m.batch)
        || m.kv_bytes_per_layer_token == 0
        || m.activation_bytes_per_token == 0
    {
        return Err(Invalid);
    }
    let mut names = HashSet::new();
    let mut weights = vec![0; m.layers + 1];
    for t in &m.tensors {
        if t.layer >= m.layers
            || t.bytes == 0
            || t.digest == [0; 32]
            || t.name.is_empty()
            || t.name.len() > 256
            || !names.insert(&t.name)
        {
            return Err(Invalid);
        }
        weights[t.layer + 1] = add(weights[t.layer + 1], t.bytes)?;
    }
    for i in 1..=m.layers {
        if weights[i] == 0 {
            return Err(Invalid);
        }
        weights[i] = add(weights[i - 1], weights[i])?;
    }
    if weights[m.layers] != m.total_bytes {
        return Err(Invalid);
    }
    let kv = mul(
        mul(m.kv_bytes_per_layer_token, m.context.into())?,
        m.batch.into(),
    )?;
    let payload = mul(m.activation_bytes_per_token, m.batch.into())?;
    let buffers = add(m.temporary_bytes, mul(payload, 2)?)?;
    let mut pools = HashSet::new();
    let mut previous = vec![None; m.layers + 1];
    previous[0] = Some(0);
    let mut choices = Vec::new();
    let mut resources = Vec::new();
    for (index, d) in devices.iter().enumerate() {
        if !d.online
            || d.pool == [0; 32]
            || !pools.insert(d.pool)
            || d.runtime == [0; 32]
            || d.compatibility == [0; 32]
            || d.compatibility != devices[0].compatibility
            || d.architecture != m.architecture
            || d.quantization != m.quantization
            || d.layer_us == 0
            || d.available > d.total
            || d.reserve == 0
            || (index > 0 && d.incoming_bytes_s == 0)
        {
            return Err(Incompatible);
        }
        let transfer = if index == 0 {
            0
        } else {
            add(
                d.latency_us,
                mul(payload, 1_000_000)?.div_ceil(d.incoming_bytes_s),
            )?
        };
        let constant = add(add(d.reserve, d.overhead)?, add(d.fragmentation, buffers)?)?;
        let mut best = vec![None; m.layers + 1];
        let mut parent = vec![0; m.layers + 1];
        for start in index..m.layers {
            let Some(cost) = previous[start] else {
                continue;
            };
            for end in start + 1..=m.layers - (devices.len() - 1 - index) {
                let count = (end - start) as u64;
                let need = add(
                    constant,
                    add(weights[end] - weights[start], mul(kv, count)?)?,
                )?;
                if need > d.available {
                    break;
                }
                let score = cost.max(add(transfer, mul(d.layer_us, count)?)?);
                if best[end].is_none_or(|old| score < old) {
                    best[end] = Some(score);
                    parent[end] = start;
                }
            }
        }
        choices.push(parent);
        resources.push((constant, transfer));
        previous = best;
    }
    let period = previous[m.layers].ok_or(Capacity)?;
    let mut end = m.layers;
    let mut stages = Vec::with_capacity(devices.len());
    let mut first = 0;
    for i in (0..devices.len()).rev() {
        let start = choices[i][end];
        let d = &devices[i];
        let count = (end - start) as u64;
        let (constant, transfer) = resources[i];
        let estimated_us = add(transfer, mul(d.layer_us, count)?)?;
        first = add(first, estimated_us)?;
        let size = weights[end] - weights[start];
        let cache = mul(kv, count)?;
        stages.push(Stage {
            pool: d.pool,
            runtime: d.runtime,
            backend: d.backend,
            start,
            end_exclusive: end,
            tensors: m
                .tensors
                .iter()
                .enumerate()
                .filter_map(|(j, t)| (start..end).contains(&t.layer).then_some(j))
                .collect(),
            weights: size,
            kv: cache,
            required: add(constant, add(size, cache)?)?,
            incoming_bytes_per_step: if i == 0 { 0 } else { payload },
            transfer_us: transfer,
            estimated_us,
        });
        end = start;
    }
    stages.reverse();
    let contract =
        Sha256::digest(serde_json::to_vec(&(1, m, devices)).map_err(|_| Invalid)?).into();
    Ok(Plan {
        model: m.model,
        contract,
        stages,
        pipeline_period_us: period,
        first_step_us: first,
    })
}

impl Plan {
    pub fn revalidate(&self, m: &Model, devices: &[Device]) -> Result<(), Refusal> {
        if self != &plan(m, devices)? {
            return Err(Refusal::Stale);
        }
        Ok(())
    }
}
