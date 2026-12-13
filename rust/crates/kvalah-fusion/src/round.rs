use crate::{canonical, error};
use kvalah_core::{
    DeviceId, ErrorCode, MAX_SAFE_INTEGER, Result, SafeIndex, Sha256Digest, TrainCursor,
};
use kvalah_protocol::hash::sha256;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const MAX_SHARD: usize = 16 * 1024 * 1024;
pub const CONTROLLED_TIMEOUT_MS: u64 = 2 * 60 * 60 * 1000;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MaskToken {
    Numeric(u8),
    Boolean(bool),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrainRow {
    pub input_ids: Vec<u32>,
    pub target_mask: Vec<MaskToken>,
}

impl TrainRow {
    pub fn supervised(&self, context: usize) -> Result<u64> {
        if !(2..=context).contains(&self.input_ids.len())
            || self.target_mask.len() != self.input_ids.len()
        {
            return Err(error(
                ErrorCode::DatasetInvalid,
                "invalid Fusion row length",
            ));
        }
        let mut count = 0;
        for (i, value) in self.target_mask.iter().enumerate() {
            let flag = match value {
                MaskToken::Numeric(0) | MaskToken::Boolean(false) => 0,
                MaskToken::Numeric(1) | MaskToken::Boolean(true) if i != 0 => 1,
                _ => {
                    return Err(error(
                        ErrorCode::DatasetInvalid,
                        "invalid supervised target mask",
                    ));
                }
            };
            count += flag;
        }
        if count == 0 {
            return Err(error(
                ErrorCode::DatasetInvalid,
                "Fusion row has no supervised tokens",
            ));
        }
        Ok(count)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Partition {
    Full,
    Layers,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorBudget {
    pub end_epoch: u64,
    pub tokens: u64,
    pub token_budget: u64,
}

#[derive(Debug, Deserialize)]
pub struct Planner {
    pub context: usize,
    pub quorum: usize,
    pub local_steps: usize,
    pub grad_accum: usize,
    pub budget: CursorBudget,
    pub position: TrainCursor,
    pub dataset_sha256: Sha256Digest,
    pub step_caps: Option<Vec<usize>>,
}

#[derive(Debug, Serialize)]
pub struct ShardPart {
    pub sha256: Sha256Digest,
    pub bytes: usize,
}

#[derive(Debug, Serialize)]
pub struct TrainArtifact {
    pub kind: &'static str,
    pub sha256: Sha256Digest,
    pub bytes: usize,
    pub source: Sha256Digest,
    pub chunk_bytes: usize,
    pub parts: Vec<ShardPart>,
}

#[derive(Debug, Serialize)]
pub struct Task {
    pub slot: usize,
    pub tokens: u64,
    pub steps: usize,
    pub row_indices: Vec<usize>,
    pub train: TrainArtifact,
    #[serde(skip)]
    pub payload: Vec<u8>,
}

#[derive(Debug, Serialize)]
pub struct DataRound {
    pub position: TrainCursor,
    pub next: TrainCursor,
    pub tasks: Vec<Task>,
    pub tokens: u64,
    #[serde(skip)]
    context: usize,
}

fn cursor(epoch: u64, index: usize) -> Result<TrainCursor> {
    Ok(TrainCursor {
        epoch: SafeIndex::try_from(epoch)?,
        index: SafeIndex::try_from(index as u64)?,
    })
}

pub fn plan(
    input: &Planner,
    train_count: usize,
    read_train: impl FnOnce(usize, usize) -> Result<Vec<TrainRow>>,
) -> Result<Option<DataRound>> {
    plan_encoded(input, train_count, None, read_train)
}

#[test]
fn encoding_changes_signed_train_bytes_without_moving_cursor() {
    let pin = sha256(b"model");
    let input = Planner {
        context: 64,
        quorum: 1,
        local_steps: 1,
        grad_accum: 1,
        budget: CursorBudget {
            end_epoch: 1,
            tokens: 0,
            token_budget: 4096,
        },
        position: cursor(0, 0).unwrap(),
        dataset_sha256: pin,
        step_caps: None,
    };
    let rows = |_: usize, _: usize| {
        Ok(vec![TrainRow {
            input_ids: vec![1, 2],
            target_mask: vec![MaskToken::Numeric(0), MaskToken::Numeric(1)],
        }])
    };
    let legacy = plan(&input, 1, rows).unwrap().unwrap();
    let current = plan_encoded(&input, 1, Some(pin), rows).unwrap().unwrap();
    assert_eq!(legacy.next, current.next);
    assert_eq!(legacy.tokens, current.tokens);
    assert_ne!(legacy.tasks[0].train.sha256, current.tasks[0].train.sha256);
    let parsed: Value = serde_json::from_slice(&current.tasks[0].payload).unwrap();
    assert_eq!(parsed["tokenizer_contract_sha256"], serde_json::json!(pin));
    assert_eq!(
        current.tasks[0].train.sha256,
        sha256(&current.tasks[0].payload)
    );
}

pub fn plan_encoded(
    input: &Planner,
    train_count: usize,
    encoding: Option<Sha256Digest>,
    read_train: impl FnOnce(usize, usize) -> Result<Vec<TrainRow>>,
) -> Result<Option<DataRound>> {
    let Planner {
        context,
        quorum,
        local_steps,
        grad_accum,
        budget,
        position,
        dataset_sha256,
        step_caps,
    } = input;
    let (context, quorum, grad_accum) = (*context, *quorum, *grad_accum);
    if !(2..=8192).contains(&context)
        || !(1..=3).contains(&quorum)
        || !(1..=200).contains(local_steps)
        || !(1..=16).contains(&grad_accum)
        || budget.tokens > budget.token_budget
        || budget.token_budget > MAX_SAFE_INTEGER
        || position.index.get() > train_count as u64
        || step_caps
            .as_ref()
            .is_some_and(|caps| caps.len() != quorum || caps.contains(&0))
    {
        return Err(error(
            ErrorCode::InvalidSchema,
            "invalid Fusion planning limits",
        ));
    }
    let mut epoch = position.epoch.get();
    let mut index = position.index.get() as usize;
    let stride = quorum * grad_accum;
    if train_count - index < stride {
        epoch = SafeIndex::try_from(epoch + 1)?.get();
        index = 0;
    }
    if epoch >= budget.end_epoch || train_count < stride || budget.tokens >= budget.token_budget {
        return Ok(None);
    }
    let max_rows = grad_accum.max(1024 * 1024 / (context * 8));
    let step_limit = (*local_steps).min(max_rows / grad_accum);
    let capacities: Vec<_> = (0..quorum)
        .map(|i| {
            step_caps
                .as_ref()
                .map_or(step_limit, |caps| step_limit.min(caps[i]))
        })
        .collect();
    let available = budget.token_budget - budget.tokens;
    let upper = capacities
        .iter()
        .sum::<usize>()
        .min((train_count - index) / grad_accum)
        .min((available / grad_accum as u64).min(usize::MAX as u64) as usize);
    if upper < quorum {
        return Ok(None);
    }
    let rows = read_train(index, upper * grad_accum)?;
    if rows.len() != upper * grad_accum {
        return Err(error(
            ErrorCode::DatasetInvalid,
            "Fusion Train source changed row count",
        ));
    }
    let tokens: Vec<_> = rows
        .iter()
        .map(|row| row.supervised(context))
        .collect::<Result<_>>()?;
    let batch = if step_caps.is_some() { 1 } else { quorum };
    let mut used = 0;
    let mut steps = 0;
    while steps + batch <= upper {
        let next: u64 = tokens[steps * grad_accum..(steps + batch) * grad_accum]
            .iter()
            .sum();
        if used + next > available {
            break;
        }
        used += next;
        steps += batch;
    }
    if steps < quorum {
        return Ok(None);
    }
    let mut counts = vec![0; quorum];
    let mut remaining = steps;
    while remaining > 0 {
        for (count, cap) in counts.iter_mut().zip(&capacities) {
            if remaining != 0 && *count < *cap {
                *count += 1;
                remaining -= 1;
            }
        }
    }
    #[derive(Serialize)]
    struct Train<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        tokenizer_contract_sha256: Option<Sha256Digest>,
        split: &'static str,
        rows: &'a [TrainRow],
    }
    let mut tasks = Vec::with_capacity(quorum);
    let mut start = 0;
    for (slot, steps) in counts.into_iter().enumerate() {
        let end = start + steps * grad_accum;
        let payload = canonical(
            &Train {
                tokenizer_contract_sha256: encoding,
                split: "train",
                rows: &rows[start..end],
            },
            MAX_SHARD,
        )?;
        let chunk_bytes = 1024 * 1024;
        let parts = payload
            .chunks(chunk_bytes)
            .map(|part| ShardPart {
                sha256: sha256(part),
                bytes: part.len(),
            })
            .collect();
        let train = TrainArtifact {
            kind: "train",
            sha256: sha256(&payload),
            bytes: payload.len(),
            source: *dataset_sha256,
            chunk_bytes,
            parts,
        };
        tasks.push(Task {
            slot,
            tokens: tokens[start..end].iter().sum(),
            steps,
            row_indices: (index + start..index + end).collect(),
            train,
            payload,
        });
        start = end;
    }
    let position = cursor(epoch, index)?;
    let next = if index + start == train_count {
        cursor(epoch + 1, 0)?
    } else {
        cursor(epoch, index + start)?
    };
    Ok(Some(DataRound {
        position,
        next,
        tasks,
        tokens: used,
        context,
    }))
}

pub fn adaptive_step_cap(max_steps: usize, wall_ms: f64, steps: usize, lease_ms: f64) -> usize {
    if !wall_ms.is_finite() || wall_ms <= 0.0 || steps == 0 {
        return max_steps;
    }
    ((lease_ms * 0.5 * steps as f64 / wall_ms).floor() as usize).clamp(1, max_steps.max(1))
}

#[derive(Clone, Debug, Serialize)]
pub struct LayerAssignment {
    pub parameter_mask: Vec<String>,
    pub result_bytes: u64,
    #[serde(skip)]
    depth: u64,
}

struct Placement<'a, F> {
    model_layers: u64,
    layers: Vec<(u64, LayerAssignment)>,
    speeds: &'a [f64],
    assess: F,
    attempts: u32,
}

impl<F> Placement<'_, F>
where
    F: FnMut(usize, &LayerAssignment) -> Result<Option<f64>>,
{
    fn place(&mut self, index: usize, slots: &mut [LayerAssignment]) -> Result<bool> {
        if index == self.layers.len() {
            return Ok(true);
        }
        self.attempts += 1;
        if self.attempts > 2048 {
            return Ok(false);
        }
        let (layer, entry) = &self.layers[index];
        let must_fill = self.layers.len() - index
            == slots.iter().filter(|s| s.parameter_mask.is_empty()).count();
        let mut candidates = Vec::new();
        for (i, slot) in slots.iter().enumerate() {
            if must_fill && !slot.parameter_mask.is_empty() {
                continue;
            }
            let mut candidate = slot.clone();
            candidate.result_bytes += entry.result_bytes;
            candidate.depth = candidate.depth.max(self.model_layers - layer);
            candidate
                .parameter_mask
                .extend(entry.parameter_mask.iter().cloned());
            candidate.parameter_mask.sort_unstable();
            if let Some(pressure) =
                (self.assess)(i, &candidate)?.filter(|n| n.is_finite() && *n >= 0.0)
            {
                let rate = self.speeds[i].max(1.0);
                let cost = (candidate.depth as f64
                    + candidate.result_bytes as f64 / (1024.0 * 1024.0))
                    / rate;
                candidates.push((i, cost, pressure, candidate));
            }
        }
        candidates.sort_unstable_by(|a, b| {
            a.1.total_cmp(&b.1)
                .then(a.2.total_cmp(&b.2))
                .then(a.0.cmp(&b.0))
        });
        for (i, _, _, candidate) in candidates {
            let previous = std::mem::replace(&mut slots[i], candidate);
            if self.place(index + 1, slots)? {
                return Ok(true);
            }
            slots[i] = previous;
        }
        Ok(false)
    }
}

pub fn partition_layers(
    expert: &crate::registry::Spec,
    speeds: &[f64],
    assess: impl FnMut(usize, &LayerAssignment) -> Result<Option<f64>>,
) -> Result<Option<Vec<LayerAssignment>>> {
    let empty = LayerAssignment {
        parameter_mask: Vec::new(),
        result_bytes: 0,
        depth: 0,
    };
    let mut layers = BTreeMap::new();
    for tensor in expert.tensors.iter().filter(|spec| spec.trainable) {
        let layer = tensor
            .name
            .split('.')
            .nth(1)
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n < expert.base.layers)
            .ok_or_else(|| error(ErrorCode::InvalidTensor, "invalid expert placement tensor"))?;
        let group = layers.entry(layer).or_insert_with(|| empty.clone());
        let bytes = tensor
            .shape
            .iter()
            .try_fold(4_u64, |a, b| a.checked_mul(*b))
            .ok_or_else(|| error(ErrorCode::TooLarge, "expert placement byte size overflow"))?;
        group.result_bytes = group
            .result_bytes
            .checked_add(bytes)
            .filter(|n| *n <= expert.bytes)
            .ok_or_else(|| {
                error(
                    ErrorCode::TooLarge,
                    "expert placement exceeds tensor schema",
                )
            })?;
        group.parameter_mask.push(tensor.name.clone());
    }
    if !(2..=3).contains(&speeds.len())
        || layers.len() < speeds.len()
        || speeds.iter().any(|n| !n.is_finite())
    {
        return Err(error(
            ErrorCode::InvalidSchema,
            "partition requires one trainable layer per Worker",
        ));
    }
    let mut slots = vec![empty; speeds.len()];
    let mut placement = Placement {
        model_layers: expert.base.layers,
        layers: layers.into_iter().collect(),
        speeds,
        assess,
        attempts: 0,
    };
    Ok(placement.place(0, &mut slots)?.then_some(slots))
}

#[derive(Debug, Deserialize)]
pub struct WorkerSnapshot {
    pub device_id: DeviceId,
    pub backend: Option<String>,
    pub model_variant: Option<String>,
    pub model_sha256: Option<Sha256Digest>,
    pub runtime: Option<Value>,
    pub checked_at: Option<u64>,
    pub alias: Option<String>,
    pub decision: Value,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct QualityRule {
    pub require_all_slots: bool,
    pub exact_tokens: bool,
    pub frozen_tensors: String,
    pub metric: String,
    pub min_relative_improvement: f64,
    pub max_relative_perplexity_growth: f64,
}

impl Default for QualityRule {
    fn default() -> Self {
        Self {
            require_all_slots: true,
            exact_tokens: true,
            frozen_tensors: "unchanged".into(),
            metric: "validation_nll".into(),
            min_relative_improvement: 0.01,
            max_relative_perplexity_growth: 0.02,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Binding {
    pub id: String,
    pub parent: Sha256Digest,
    pub parent_version: u64,
    pub dataset_sha256: Sha256Digest,
    pub context: usize,
    pub partition: Partition,
    pub workers: Vec<DeviceId>,
    pub parameter_masks: Option<Vec<Vec<String>>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Slot {
    pub slot: usize,
    pub device_id: DeviceId,
    pub backend: Option<String>,
    pub model_variant: Option<String>,
    pub model_sha256: Option<Sha256Digest>,
    pub runtime: Option<Value>,
    pub train_indices: Vec<usize>,
    pub train_sha256: Sha256Digest,
    pub tokens: u64,
    pub steps: usize,
    pub parameter_mask: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
pub struct PreviewSlot {
    #[serde(flatten)]
    pub contract: Slot,
    pub checked_at: Option<u64>,
    pub alias: Option<String>,
    pub decision: Value,
}

#[derive(Debug, Serialize)]
pub struct ControlledContract {
    id: String,
    allowed_workers: Vec<DeviceId>,
    parent: Sha256Digest,
    parent_version: u64,
    dataset_sha256: Sha256Digest,
    context: usize,
    cursor: TrainCursor,
    next_cursor: TrainCursor,
    quorum: usize,
    train_tokens: u64,
    aggregation: &'static str,
    missing_result: MissingResult,
    acceptance: QualityRule,
    slots: Vec<Slot>,
}

#[derive(Debug, Serialize)]
struct MissingResult {
    policy: &'static str,
    timeout_ms: u64,
}

#[derive(Debug, Serialize)]
pub struct Preview {
    contract: ControlledContract,
    digest: Sha256Digest,
    slots: Vec<PreviewSlot>,
    ready: bool,
    sealable: bool,
}

#[derive(Debug, Serialize)]
pub struct Confirmed {
    #[serde(flatten)]
    contract: ControlledContract,
    sha256: Sha256Digest,
    expires: u64,
}

impl Preview {
    pub fn digest(&self) -> Sha256Digest {
        self.digest
    }

    pub fn confirm(
        self,
        approved: Sha256Digest,
        now_ms: u64,
        allow_waiting: bool,
    ) -> Result<Confirmed> {
        if approved != self.digest {
            return Err(error(ErrorCode::Stale, "controlled Train plan changed"));
        }
        if !self.sealable {
            return Err(error(
                ErrorCode::RuntimeRequired,
                "named slots require a verified model and runtime",
            ));
        }
        if !self.ready && !allow_waiting {
            return Err(error(
                ErrorCode::Paused,
                "named slot admission has not passed",
            ));
        }
        let expires = now_ms
            .checked_add(CONTROLLED_TIMEOUT_MS)
            .filter(|end| *end <= MAX_SAFE_INTEGER)
            .ok_or_else(|| error(ErrorCode::InvalidSchema, "controlled deadline overflow"))?;
        Ok(Confirmed {
            contract: self.contract,
            sha256: self.digest,
            expires,
        })
    }
}

impl Confirmed {
    pub fn slot(&self, worker: &DeviceId, now_ms: u64) -> Result<&Slot> {
        if now_ms >= self.expires {
            return Err(error(ErrorCode::LeaseExpired, "controlled round expired"));
        }
        self.contract
            .slots
            .iter()
            .find(|slot| &slot.device_id == worker)
            .ok_or_else(|| error(ErrorCode::NotOwner, "worker has no confirmed slot"))
    }
}

pub fn preview(binding: Binding, rows: &DataRound, registry: &[WorkerSnapshot]) -> Result<Preview> {
    let quorum = rows.tasks.len();
    let valid_masks = binding.parameter_masks.as_ref().is_some_and(|masks| {
        masks.len() == quorum
            && masks
                .iter()
                .all(|m| !m.is_empty() && m.iter().collect::<BTreeSet<_>>().len() == m.len())
    });
    if !(1..=3).contains(&quorum)
        || binding.workers.len() != quorum
        || binding.workers.iter().collect::<BTreeSet<_>>().len() != quorum
        || binding.context != rows.context
        || binding.id.is_empty()
        || binding.id.len() > 150
        || binding.parameter_masks.is_some() && !valid_masks
        || rows
            .tasks
            .iter()
            .enumerate()
            .any(|(index, task)| task.slot != index || task.train.source != binding.dataset_sha256)
    {
        return Err(error(
            ErrorCode::InvalidSchema,
            "invalid controlled Fusion slot binding",
        ));
    }
    let mut slots = Vec::with_capacity(quorum);
    for (task, device_id) in rows.tasks.iter().zip(&binding.workers) {
        let state = registry.iter().find(|state| &state.device_id == device_id);
        let contract = Slot {
            slot: task.slot,
            device_id: device_id.clone(),
            backend: state.and_then(|s| s.backend.clone()),
            model_variant: state.and_then(|s| s.model_variant.clone()),
            model_sha256: state.and_then(|s| s.model_sha256),
            runtime: state.and_then(|s| s.runtime.clone()),
            train_indices: task.row_indices.clone(),
            train_sha256: task.train.sha256,
            tokens: task.tokens,
            steps: task.steps,
            parameter_mask: binding
                .parameter_masks
                .as_ref()
                .map(|m| m[task.slot].clone()),
        };
        slots.push(PreviewSlot {
            contract,
            checked_at: state.and_then(|s| s.checked_at),
            alias: state.and_then(|s| s.alias.clone()),
            decision: state.map_or_else(
                || serde_json::json!({"code":"DEVICE_OFFLINE"}),
                |s| s.decision.clone(),
            ),
        });
    }
    let sealable = (binding.partition == Partition::Full || valid_masks)
        && slots.iter().all(|slot| {
            let c = &slot.contract;
            c.model_sha256.is_some()
                && c.runtime.as_ref().is_some_and(|value| {
                    value["fingerprint"]
                        .as_str()
                        .is_some_and(|s| s.parse::<Sha256Digest>().is_ok())
                })
        });
    let ready = sealable && slots.iter().all(|slot| slot.decision["code"] == "ELIGIBLE");
    let contract = ControlledContract {
        id: binding.id,
        allowed_workers: binding.workers,
        parent: binding.parent,
        parent_version: binding.parent_version,
        dataset_sha256: binding.dataset_sha256,
        context: binding.context,
        cursor: rows.position,
        next_cursor: rows.next,
        quorum,
        train_tokens: rows.tokens,
        aggregation: if binding.partition == Partition::Layers {
            "masked-fedavg"
        } else {
            "fedavg"
        },
        missing_result: MissingResult {
            policy: "wait_for_named_workers_then_reject",
            timeout_ms: CONTROLLED_TIMEOUT_MS,
        },
        acceptance: QualityRule::default(),
        slots: slots.iter().map(|slot| slot.contract.clone()).collect(),
    };
    let digest = sha256(&canonical(&contract, MAX_SHARD)?);
    Ok(Preview {
        contract,
        digest,
        slots,
        ready,
        sealable,
    })
}
