use crate::error;
use kvalah_core::{ErrorCode, MAX_SAFE_INTEGER, Result, Sha256Digest};
use kvalah_protocol::{
    canonical::Limits,
    hash::{hash_json, sha256},
    tensors::{self, Layout, Tensor, TensorSpec},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Cursor,
};

const MEMORY_LIMIT: u64 = 64 * 1024 * 1024;
type Sums = BTreeMap<String, Vec<f64>>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Algorithm {
    FedAvg,
    FedAvgM,
    FedAdam,
    FedYogi,
    FedProx,
    DiLoCo,
}

#[derive(Debug, Deserialize)]
pub struct Expert {
    pub id: String,
    pub schema_sha256: Sha256Digest,
    pub tensors: Vec<TensorSpec>,
    pub checkpoint: Checkpoint,
}

#[derive(Debug, Deserialize)]
pub struct Checkpoint {
    pub hash: Sha256Digest,
    pub frozen: Sha256Digest,
}

#[derive(Debug, Deserialize)]
pub struct Round {
    pub id: String,
    pub expert: String,
    pub parent: Sha256Digest,
    pub schema: Sha256Digest,
    pub frozen: Sha256Digest,
    pub algorithm: Algorithm,
    #[serde(default)]
    pub config: Value,
    pub min_devices: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Assignment {
    pub id: String,
    pub device: String,
    pub tokens: u64,
    pub group: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdateIdentity {
    pub id: String,
    pub device: String,
    pub round: String,
    pub expert: String,
    pub parent: Sha256Digest,
    pub schema: Sha256Digest,
    pub frozen: Sha256Digest,
    pub config: Sha256Digest,
    pub tokens: u64,
    pub payload_sha256: Sha256Digest,
}

pub struct Update<'a> {
    pub identity: &'a UpdateIdentity,
    pub payload: &'a [u8],
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OptimizerState {
    pub algorithm: Algorithm,
    pub config: Sha256Digest,
    pub parent: Sha256Digest,
    pub expert: String,
    pub moments: Sums,
    pub squares: Sums,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PartialReduction {
    pub region: String,
    pub updates: Vec<String>,
    pub tokens: u64,
    pub sums: Sums,
}

#[derive(Debug, Serialize)]
pub struct Metrics {
    pub total_tokens: u64,
    pub updates: Vec<String>,
    pub groups: BTreeMap<String, u64>,
}

pub struct Aggregated {
    pub payload: Vec<u8>,
    pub state: OptimizerState,
    pub metrics: Metrics,
}

pub struct Request<'a> {
    pub expert: &'a Expert,
    pub round: &'a Round,
    pub base: &'a [u8],
    pub assignments: &'a [Assignment],
    pub previous: Option<&'a OptimizerState>,
    pub max_norm: f64,
}

type TensorBytes<'a> = BTreeMap<String, &'a [u8]>;

struct Prepared<'a> {
    request: Request<'a>,
    lr: f64,
    beta1: f64,
    beta2: f64,
    eps: f64,
    config: Sha256Digest,
    schema: Vec<TensorSpec>,
    base: TensorBytes<'a>,
}

fn tensor_bytes<'a>(input: &'a [u8], schema: &[TensorSpec]) -> Result<TensorBytes<'a>> {
    let header = tensors::header_from_bytes(input, Layout::Fusion, MEMORY_LIMIT)?;
    let ranges: BTreeMap<_, _> = header
        .tensors
        .into_iter()
        .map(|r| (r.name.clone(), r))
        .collect();
    if ranges.len() != schema.len() {
        return Err(error(
            ErrorCode::InvalidTensor,
            "expert tensor count differs",
        ));
    }
    let mut result = BTreeMap::new();
    for spec in schema {
        let range = ranges
            .get(&spec.name)
            .filter(|r| r.shape == spec.shape && spec.dtype == "F32")
            .ok_or_else(|| {
                error(
                    ErrorCode::InvalidTensor,
                    "expert tensor is missing or has a different shape",
                )
            })?;
        let start = range.start as usize;
        let bytes = &input[start..start + range.bytes as usize];
        if floats(bytes).any(|f| !f.is_finite()) {
            return Err(error(ErrorCode::Nonfinite, "expert tensor is not finite"));
        }
        if result.insert(spec.name.clone(), bytes).is_some() {
            return Err(error(
                ErrorCode::InvalidTensor,
                "duplicate expert tensor descriptor",
            ));
        }
    }
    Ok(result)
}

fn floats(bytes: &[u8]) -> impl Iterator<Item = f64> + '_ {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f64::from(f32::from_le_bytes(*bytes)))
}

impl<'a> Prepared<'a> {
    fn new(request: Request<'a>) -> Result<Self> {
        let Request {
            expert,
            round,
            base,
            previous,
            max_norm,
            ..
        } = request;
        let config = if round.config.is_null() {
            json!({})
        } else {
            round.config.clone()
        };
        let number = |key: &str, fallback: f64| -> Result<f64> {
            let value = &config[key];
            if value.is_null() {
                Ok(fallback)
            } else {
                value.as_f64().ok_or_else(|| {
                    error(
                        ErrorCode::InvalidSchema,
                        "non-numeric outer optimizer parameter",
                    )
                })
            }
        };
        let lr = number(
            "lr",
            if round.algorithm == Algorithm::FedAvgM {
                1.0
            } else {
                0.1
            },
        )?;
        let beta1 = number("beta1", 0.9)?;
        let beta2 = number("beta2", 0.99)?;
        let eps = number("eps", 1e-3)?;
        if !config.is_object()
            || round.id.is_empty()
            || !max_norm.is_finite()
            || max_norm <= 0.0
            || !(lr > 0.0
                && lr <= 10.0
                && (0.0..1.0).contains(&beta1)
                && (0.0..1.0).contains(&beta2)
                && eps > 0.0
                && eps <= 1.0)
            || round.algorithm == Algorithm::FedProx && number("mu", 0.0)? <= 0.0
        {
            return Err(error(
                ErrorCode::InvalidSchema,
                "invalid expert aggregation configuration",
            ));
        }
        if base.len() as u64 > MEMORY_LIMIT {
            return Err(error(
                ErrorCode::TooLarge,
                "expert artifact exceeds the memory profile",
            ));
        }
        if round.expert != expert.id
            || round.schema != expert.schema_sha256
            || round.parent != expert.checkpoint.hash
            || round.frozen != expert.checkpoint.frozen
            || sha256(base) != round.parent
        {
            return Err(error(ErrorCode::Conflict, "expert round ancestry differs"));
        }
        let config_bytes =
            serde_json::to_vec(&json!({"algorithm":round.algorithm, "config":config}))
                .map_err(|_| error(ErrorCode::InvalidSchema, "invalid optimizer configuration"))?;
        let config = hash_json(&config_bytes, Limits::default())?;
        if previous.is_some_and(|state| {
            state.algorithm != round.algorithm
                || state.config != config
                || state.parent != round.parent
                || state.expert != expert.id
        }) {
            return Err(error(
                ErrorCode::Conflict,
                "outer optimizer state has the wrong parent",
            ));
        }
        let verified = tensors::verify_file(
            &mut Cursor::new(base),
            base.len() as u64,
            Layout::Fusion,
            Some(&expert.tensors),
        )?;
        if verified.frozen != round.frozen {
            return Err(error(
                ErrorCode::FrozenAChanged,
                "expert frozen tensors differ",
            ));
        }
        let schema: Vec<_> = expert
            .tensors
            .iter()
            .filter(|s| s.trainable)
            .cloned()
            .collect();
        if schema.is_empty() {
            return Err(error(
                ErrorCode::InvalidSchema,
                "expert has no trainable tensors",
            ));
        }
        let base = tensor_bytes(base, &expert.tensors)?;
        Ok(Self {
            request,
            lr,
            beta1,
            beta2,
            eps,
            config,
            schema,
            base,
        })
    }

    fn targets(&self) -> Result<BTreeMap<&str, &Assignment>> {
        let map: BTreeMap<_, _> = self
            .request
            .assignments
            .iter()
            .map(|a| (a.id.as_str(), a))
            .collect();
        if map.len() != self.request.assignments.len() {
            return Err(error(ErrorCode::InvalidSchema, "duplicate assignments"));
        }
        Ok(map)
    }

    fn collect(&self, mut updates: Vec<Update<'_>>) -> Result<Vec<PartialReduction>> {
        if updates.is_empty() {
            return Err(error(ErrorCode::InvalidSchema, "no updates to reduce"));
        }
        let assignments = self.targets()?;
        let mut seen = BTreeSet::new();
        let mut devices = BTreeSet::new();
        let mut groups = BTreeMap::new();
        let round = self.request.round;
        updates.sort_unstable_by(|a, b| {
            a.identity
                .id
                .encode_utf16()
                .cmp(b.identity.id.encode_utf16())
        });
        let mut total = 0;
        for update in updates {
            let u = update.identity;
            let assigned = assignments
                .get(u.id.as_str())
                .filter(|a| {
                    a.device == u.device
                        && a.tokens == u.tokens
                        && (1..=MAX_SAFE_INTEGER).contains(&a.tokens)
                })
                .ok_or_else(|| {
                    error(
                        ErrorCode::Conflict,
                        "update does not match a token-weighted assignment",
                    )
                })?;
            if !seen.insert(&u.id)
                || !devices.insert(&u.device)
                || u.round != round.id
                || u.expert != round.expert
                || u.parent != round.parent
                || u.schema != round.schema
                || u.frozen != round.frozen
                || u.config != self.config
                || update.payload.len() as u64 > MEMORY_LIMIT
                || sha256(update.payload) != u.payload_sha256
            {
                return Err(error(ErrorCode::Conflict, "expert update identity differs"));
            }
            weight(&mut total, assigned.tokens)?;
            let values = tensor_bytes(update.payload, &self.schema)?;
            let mut norm = 0.0;
            for spec in &self.schema {
                for (p, c) in floats(self.base[&spec.name]).zip(floats(values[&spec.name])) {
                    let d = p - c;
                    norm += d * d;
                }
            }
            if !norm.is_finite() || norm.sqrt() > self.request.max_norm {
                return Err(error(
                    ErrorCode::InvalidTensor,
                    "expert update exceeds norm limit",
                ));
            }
            let group = groups
                .entry(&assigned.group)
                .or_insert_with(|| PartialReduction {
                    region: assigned.group.clone(),
                    updates: Vec::new(),
                    tokens: 0,
                    sums: self
                        .schema
                        .iter()
                        .map(|s| (s.name.clone(), vec![0.0; self.base[&s.name].len() / 4]))
                        .collect(),
                });
            group.tokens += assigned.tokens;
            group.updates.push(u.id.clone());
            for (name, sum) in &mut group.sums {
                for (out, x) in sum.iter_mut().zip(floats(values[name])) {
                    *out += assigned.tokens as f64 * x;
                }
            }
        }
        Ok(groups.into_values().collect())
    }

    fn validate_partials(&self, partials: &[PartialReduction]) -> Result<()> {
        let assignments = self.targets()?;
        let mut regions = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut devices = BTreeSet::new();
        if partials.is_empty() {
            return Err(error(
                ErrorCode::InvalidSchema,
                "missing regional reductions",
            ));
        }
        for partial in partials {
            if !regions.insert(&partial.region)
                || partial.updates.is_empty()
                || partial.sums.len() != self.schema.len()
            {
                return Err(error(
                    ErrorCode::Conflict,
                    "invalid or duplicate regional reduction",
                ));
            }
            let mut tokens = 0;
            for id in &partial.updates {
                let assigned = assignments
                    .get(id.as_str())
                    .filter(|a| a.group == partial.region)
                    .ok_or_else(|| {
                        error(
                            ErrorCode::Conflict,
                            "regional contributor is outside the assignment",
                        )
                    })?;
                if !ids.insert(id)
                    || !devices.insert(&assigned.device)
                    || !(1..=MAX_SAFE_INTEGER).contains(&assigned.tokens)
                {
                    return Err(error(
                        ErrorCode::Conflict,
                        "regional contributor is duplicated or has an invalid weight",
                    ));
                }
                weight(&mut tokens, assigned.tokens)?;
            }
            if tokens != partial.tokens {
                return Err(error(
                    ErrorCode::TokenMismatch,
                    "regional weight differs from assigned tokens",
                ));
            }
            let mut norm = 0.0;
            for spec in &self.schema {
                let base = self.base[&spec.name];
                let sum = partial
                    .sums
                    .get(&spec.name)
                    .filter(|s| s.len() == base.len() / 4)
                    .ok_or_else(|| {
                        error(
                            ErrorCode::InvalidTensor,
                            "invalid regional numerator tensor",
                        )
                    })?;
                for (avg, prior) in sum.iter().zip(floats(base)) {
                    if !avg.is_finite() {
                        return Err(error(
                            ErrorCode::Nonfinite,
                            "regional numerator is not finite",
                        ));
                    }
                    let delta = *avg / tokens as f64 - prior;
                    norm += delta * delta;
                }
            }
            let tolerance = self.request.max_norm * (1.0 + 1e-12);
            if !norm.is_finite() || norm > tolerance * tolerance {
                return Err(error(
                    ErrorCode::UpdateNormLimit,
                    "regional update exceeds norm limit",
                ));
            }
        }
        Ok(())
    }

    fn finish(&self, mut groups: Vec<PartialReduction>) -> Result<Aggregated> {
        groups.sort_unstable_by(|a, b| a.region.encode_utf16().cmp(b.region.encode_utf16()));
        let mut updates: Vec<_> = groups
            .iter()
            .flat_map(|g| g.updates.iter().cloned())
            .collect();
        updates.sort_unstable_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        let mut total = 0;
        for group in &groups {
            weight(&mut total, group.tokens)?;
        }
        let round = self.request.round;
        let quorum = round.min_devices.unwrap_or(1);
        if quorum == 0 || updates.len() < quorum || total == 0 {
            return Err(error(
                ErrorCode::Unavailable,
                "expert quorum or token budget was not reached",
            ));
        }
        let mut entries = BTreeMap::new();
        let mut moments = BTreeMap::new();
        let mut squares = BTreeMap::new();
        for spec in &self.schema {
            let old = self.base[&spec.name];
            let size = old.len() / 4;
            let mut data = Vec::with_capacity(old.len());
            let mut m = Vec::with_capacity(size);
            let mut v = Vec::with_capacity(size);
            let previous = self
                .request
                .previous
                .map(|p| {
                    let valid = |state: &'a Sums| {
                        state
                            .get(&spec.name)
                            .map(Vec::as_slice)
                            .filter(|values| values.len() == size)
                            .ok_or_else(|| {
                                error(
                                    ErrorCode::InvalidSchema,
                                    "outer optimizer state has the wrong shape",
                                )
                            })
                    };
                    Ok::<_, kvalah_core::KvalahError>((valid(&p.moments)?, valid(&p.squares)?))
                })
                .transpose()?;
            let sources: Vec<_> = groups.iter().map(|g| &g.sums[&spec.name]).collect();
            for (idx, prior) in floats(old).enumerate() {
                let mut sum = 0.0_f64;
                for group in &sources {
                    sum += group[idx];
                }
                let endpoint = sum / total as f64;
                let (old_m, old_v) = previous.map_or((0.0, 0.0), |(m, v)| (m[idx], v[idx]));
                let (value, momentum, variance) = self.outer_step(prior, endpoint, old_m, old_v)?;
                let value = value as f32;
                if !value.is_finite() || !momentum.is_finite() || !variance.is_finite() {
                    return Err(error(
                        ErrorCode::Nonfinite,
                        "outer optimizer produced a non-finite value",
                    ));
                }
                data.extend_from_slice(&value.to_le_bytes());
                m.push(momentum);
                v.push(variance);
            }
            entries.insert(&spec.name, data);
            moments.insert(spec.name.clone(), m);
            squares.insert(spec.name.clone(), v);
        }
        let tensors: Vec<_> = self
            .request
            .expert
            .tensors
            .iter()
            .map(|spec| Tensor {
                name: &spec.name,
                shape: &spec.shape,
                data: entries
                    .get(&spec.name)
                    .map_or(self.base[&spec.name], Vec::as_slice),
            })
            .collect();
        let mut payload = Vec::new();
        tensors::write_tensors(&mut payload, &tensors, Layout::Legacy, None, MEMORY_LIMIT)?;
        Ok(Aggregated {
            state: OptimizerState {
                algorithm: round.algorithm,
                config: self.config,
                parent: sha256(&payload),
                expert: round.expert.clone(),
                moments,
                squares,
            },
            metrics: Metrics {
                total_tokens: total,
                updates,
                groups: groups.into_iter().map(|g| (g.region, g.tokens)).collect(),
            },
            payload,
        })
    }

    fn outer_step(
        &self,
        prior: f64,
        endpoint: f64,
        old_m: f64,
        old_v: f64,
    ) -> Result<(f64, f64, f64)> {
        let algorithm = self.request.round.algorithm;
        if matches!(algorithm, Algorithm::FedAvg | Algorithm::FedProx) {
            return Ok((endpoint, 0.0, 0.0));
        }
        if !old_m.is_finite() || !old_v.is_finite() || old_v < 0.0 {
            return Err(error(
                ErrorCode::InvalidSchema,
                "invalid outer optimizer moment",
            ));
        }
        let gradient = prior - endpoint;
        if matches!(algorithm, Algorithm::FedAvgM | Algorithm::DiLoCo) {
            let m = self.beta1 * old_m + gradient;
            let direction = if algorithm == Algorithm::DiLoCo {
                gradient + self.beta1 * m
            } else {
                m
            };
            return Ok((prior - self.lr * direction, m, 0.0));
        }
        let m = self.beta1 * old_m + (1.0 - self.beta1) * gradient;
        let squared = gradient * gradient;
        let v = if algorithm == Algorithm::FedAdam {
            self.beta2 * old_v + (1.0 - self.beta2) * squared
        } else {
            let diff = old_v - squared;
            let sign = if diff == 0.0 { diff } else { diff.signum() };
            old_v - (1.0 - self.beta2) * sign * squared
        };
        Ok((prior - self.lr * m / (v.sqrt() + self.eps), m, v))
    }
}

fn weight(total: &mut u64, value: u64) -> Result<()> {
    if value > MAX_SAFE_INTEGER || *total > MAX_SAFE_INTEGER - value {
        return Err(error(
            ErrorCode::InvalidSchema,
            "supervised token weight overflow",
        ));
    }
    *total += value;
    Ok(())
}

pub fn aggregate(request: Request<'_>, updates: Vec<Update<'_>>) -> Result<Aggregated> {
    let prepared = Prepared::new(request)?;
    let groups = prepared.collect(updates)?;
    prepared.finish(groups)
}

pub fn regional_sums(
    request: Request<'_>,
    updates: Vec<Update<'_>>,
    region: &str,
) -> Result<PartialReduction> {
    let prepared = Prepared::new(request)?;
    if prepared
        .request
        .assignments
        .iter()
        .any(|a| a.group != region)
    {
        return Err(error(
            ErrorCode::ForbiddenScope,
            "assignments cross the regional boundary",
        ));
    }
    prepared
        .collect(updates)?
        .pop()
        .ok_or_else(|| error(ErrorCode::InvalidSchema, "missing regional contributors"))
}

pub fn reduce_regions(request: Request<'_>, partials: Vec<PartialReduction>) -> Result<Aggregated> {
    let prepared = Prepared::new(request)?;
    prepared.validate_partials(&partials)?;
    prepared.finish(partials)
}
