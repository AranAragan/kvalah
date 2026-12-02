use crate::error;
use kvalah_core::{ErrorCode, MAX_SAFE_INTEGER, Result, Sha256Digest};
use kvalah_protocol::{
    legacy::test_tensor_specs,
    tensors::{self, Layout, MAX_STREAM_BYTES, Metadata, TensorRange, TensorSpec},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Seek, SeekFrom, Write},
    time::Instant,
};

const BLOCK: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum ComputeProfile {
    #[serde(rename = "tiny-test-ffa-r4")]
    Smoke,
    #[serde(rename = "ministral3b-ffa-r8-v1")]
    Ministral3b,
}

impl ComputeProfile {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Smoke => "tiny-test-ffa-r4",
            Self::Ministral3b => "ministral3b-ffa-r8-v1",
        }
    }

    pub fn specs(self) -> Vec<TensorSpec> {
        if matches!(self, Self::Smoke) {
            return test_tensor_specs(true);
        }
        let mut specs = Vec::with_capacity(104);
        for layer in 0..26 {
            for (target, width) in [("q_proj", 4096), ("v_proj", 1024)] {
                let name = format!("layers.{layer}.self_attn.{target}");
                specs.push(TensorSpec {
                    name: format!("{name}.A"),
                    dtype: "F32".into(),
                    shape: vec![8, 3072],
                    trainable: false,
                });
                specs.push(TensorSpec {
                    name: format!("{name}.B"),
                    dtype: "F32".into(),
                    shape: vec![width, 8],
                    trainable: true,
                });
            }
        }
        specs
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateOrder {
    #[default]
    Sorted,
    Given,
}

pub struct Source<R> {
    pub reader: R,
    pub bytes: u64,
    pub sha256: Sha256Digest,
}

pub struct Update<R> {
    pub id: String,
    pub device: String,
    pub tokens: u64,
    pub file: Source<R>,
    pub mask: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputeRound {
    pub profile: ComputeProfile,
    pub frozen: Sha256Digest,
    pub round: u64,
    #[serde(default)]
    pub order: UpdateOrder,
}

pub struct FusionRound<'a> {
    pub schema: &'a [TensorSpec],
    pub frozen: Sha256Digest,
    pub min_devices: usize,
    pub max_delta_norm: f64,
    pub required_coverage: Option<&'a [String]>,
}

#[derive(Debug, Serialize)]
pub struct Reduction {
    pub order: Vec<String>,
    pub weights: Vec<u64>,
    pub total: u64,
    pub bytes: u64,
    pub frozen: Sha256Digest,
    pub io: IoStats,
}

#[derive(Debug, Default, Serialize)]
pub struct IoStats {
    pub input_bytes: u64,
    pub verified_ms: f64,
    pub accumulation_ms: f64,
    pub serialization_ms: f64,
    pub output_bytes: u64,
}

struct Checked<R> {
    reader: R,
    ranges: BTreeMap<String, TensorRange>,
}

struct Contributor<R> {
    id: String,
    weight: u64,
    data: Checked<R>,
    norm: f64,
}

fn io_error(_: std::io::Error) -> kvalah_core::KvalahError {
    error(ErrorCode::DiskSpace, "tensor input or output I/O failed")
}

impl<R: Read + Seek> Checked<R> {
    fn open(
        mut file: Source<R>,
        schema: &[TensorSpec],
        layout: Layout,
        frozen: Option<Sha256Digest>,
    ) -> Result<Self> {
        let got = tensors::verify_file(&mut file.reader, file.bytes, layout, Some(schema))?;
        if got.sha256 != file.sha256 {
            return Err(error(
                ErrorCode::HashMismatch,
                "tensor artifact digest mismatch",
            ));
        }
        if frozen.is_some_and(|digest| digest != got.frozen) {
            return Err(error(
                ErrorCode::FrozenAChanged,
                "parent frozen tensors differ",
            ));
        }
        let header = tensors::read_header(&mut file.reader, file.bytes, layout, MAX_STREAM_BYTES)?;
        Ok(Self {
            reader: file.reader,
            ranges: header
                .tensors
                .into_iter()
                .map(|range| (range.name.clone(), range))
                .collect(),
        })
    }

    fn read(&mut self, offset: u64, into: &mut [u8]) -> Result<()> {
        self.reader
            .seek(SeekFrom::Start(offset))
            .map_err(io_error)?;
        self.reader.read_exact(into).map_err(io_error)
    }
}

struct Contract<'a> {
    schema: &'a [TensorSpec],
    frozen: Sha256Digest,
    layout: Layout,
    metadata: Option<&'a Metadata>,
    order: UpdateOrder,
    min_devices: usize,
    max_norm: Option<f64>,
    required_coverage: Option<&'a [String]>,
}

/// Read directly from immutable accepted CAS artifacts. The output writer is
/// staging storage. It becomes a checkpoint only after successful verification.
pub fn compute<R: Read + Seek>(
    parent: Source<R>,
    updates: Vec<Update<R>>,
    output: impl Write,
    round: &ComputeRound,
) -> Result<Reduction> {
    let schema = round.profile.specs();
    let metadata = vec![
        ("kind".into(), "kvalah-ffa-adapter".into()),
        ("profile".into(), round.profile.name().into()),
        ("round".into(), round.round.to_string()),
    ];
    if round.round == 0 || updates.iter().any(|update| update.mask.is_some()) {
        return Err(error(
            ErrorCode::InvalidSchema,
            "invalid Compute aggregation round",
        ));
    }
    reduce(
        parent,
        updates,
        output,
        Contract {
            schema: &schema,
            frozen: round.frozen,
            layout: Layout::Legacy,
            metadata: Some(&metadata),
            order: round.order,
            min_devices: 1,
            max_norm: None,
            required_coverage: None,
        },
    )
}

pub fn file_backed<R: Read + Seek>(
    parent: Source<R>,
    updates: Vec<Update<R>>,
    output: impl Write,
    round: &FusionRound<'_>,
) -> Result<Reduction> {
    if !round.max_delta_norm.is_finite() || round.max_delta_norm <= 0.0 {
        return Err(error(
            ErrorCode::InvalidSchema,
            "invalid streamed update norm",
        ));
    }
    reduce(
        parent,
        updates,
        output,
        Contract {
            schema: round.schema,
            frozen: round.frozen,
            layout: Layout::Fusion,
            metadata: None,
            order: UpdateOrder::Sorted,
            min_devices: round.min_devices,
            max_norm: Some(round.max_delta_norm),
            required_coverage: round.required_coverage,
        },
    )
}

fn update_schema(active: &[TensorSpec], mask: Option<&[String]>) -> Result<Vec<TensorSpec>> {
    let Some(mask) = mask else {
        return Ok(active.to_vec());
    };
    let selected: BTreeSet<_> = mask.iter().map(String::as_str).collect();
    let schema: Vec<_> = active
        .iter()
        .filter(|spec| selected.contains(spec.name.as_str()))
        .cloned()
        .collect();
    if mask.is_empty() || selected.len() != mask.len() || schema.len() != mask.len() {
        return Err(error(
            ErrorCode::InvalidSchema,
            "invalid trainable tensor mask",
        ));
    }
    Ok(schema)
}

fn reduce<R: Read + Seek>(
    parent: Source<R>,
    mut updates: Vec<Update<R>>,
    mut output: impl Write,
    contract: Contract<'_>,
) -> Result<Reduction> {
    let start = Instant::now();
    if contract.min_devices == 0 || updates.len() < contract.min_devices || updates.len() > 16 {
        return Err(error(ErrorCode::InvalidSchema, "invalid reduction quorum"));
    }
    if parent.bytes > MAX_STREAM_BYTES
        || updates
            .iter()
            .any(|update| update.file.bytes > MAX_STREAM_BYTES)
    {
        return Err(error(
            ErrorCode::TooLarge,
            "tensor artifact exceeds the streaming limit",
        ));
    }
    if matches!(contract.order, UpdateOrder::Sorted) {
        updates.sort_unstable_by(|a, b| a.id.encode_utf16().cmp(b.id.encode_utf16()));
    }
    let mut ids = BTreeSet::new();
    let mut devices = BTreeSet::new();
    let mut total = 0;
    for update in &updates {
        if update.id.is_empty()
            || update.device.is_empty()
            || !ids.insert(&update.id)
            || !devices.insert(&update.device)
        {
            return Err(error(
                ErrorCode::Conflict,
                "duplicate or invalid reduction contributor",
            ));
        }
        if !(1..=MAX_SAFE_INTEGER).contains(&update.tokens) {
            return Err(error(
                ErrorCode::NoTargetTokens,
                "invalid supervised token weight",
            ));
        }
        total += update.tokens;
        if total > MAX_SAFE_INTEGER {
            return Err(error(
                ErrorCode::InvalidSchema,
                "supervised token weight overflow",
            ));
        }
    }
    let mut io = IoStats {
        input_bytes: parent.bytes + updates.iter().map(|u| u.file.bytes).sum::<u64>(),
        ..IoStats::default()
    };
    let active: Vec<_> = contract
        .schema
        .iter()
        .filter(|t| t.trainable)
        .cloned()
        .collect();
    if active.is_empty() {
        return Err(error(
            ErrorCode::InvalidSchema,
            "no trainable tensor in the pinned schema",
        ));
    }
    let mut parent = Checked::open(
        parent,
        contract.schema,
        contract.layout,
        Some(contract.frozen),
    )?;
    let mut contributors = Vec::with_capacity(updates.len());
    for update in updates {
        let selected = update_schema(&active, update.mask.as_deref())?;
        contributors.push(Contributor {
            id: update.id,
            weight: update.tokens,
            data: Checked::open(update.file, &selected, contract.layout, None)?,
            norm: 0.0,
        });
    }
    if let Some(coverage) = contract.required_coverage {
        for name in coverage {
            if !contributors
                .iter()
                .any(|u| u.data.ranges.contains_key(name))
            {
                return Err(error(
                    ErrorCode::InvalidSchema,
                    "a required tensor has no accepted contributor",
                ));
            }
        }
    }
    io.verified_ms = start.elapsed().as_secs_f64() * 1000.0;
    let start = Instant::now();
    let bytes = tensors::write_tensor_header(
        &mut output,
        contract.schema,
        contract.layout,
        contract.metadata,
        MAX_STREAM_BYTES,
    )?;
    io.serialization_ms += start.elapsed().as_secs_f64() * 1000.0;

    let mut ordered: Vec<_> = contract.schema.iter().collect();
    ordered.sort_unstable_by(|a, b| a.name.encode_utf16().cmp(b.name.encode_utf16()));
    let mut source_bytes = vec![0; BLOCK];
    let mut parent_bytes = vec![0; BLOCK];
    let mut sums = vec![0.0_f64; BLOCK / 4];
    let limit = contract.max_norm.map(|norm| norm * norm);
    for spec in ordered {
        let range = &parent.ranges[&spec.name];
        let (base_start, base_bytes) = (range.start, range.bytes);
        let mut sources: Vec<_> = contributors
            .iter_mut()
            .filter_map(|u| {
                u.data
                    .ranges
                    .get(&spec.name)
                    .map(|r| r.start)
                    .map(|offset| (u, offset))
            })
            .collect();
        let tokens: u64 = sources.iter().map(|(u, _)| u.weight).sum();
        for offset in (0..base_bytes).step_by(BLOCK) {
            let size = (base_bytes - offset).min(BLOCK as u64) as usize;
            let result = &mut parent_bytes[..size];
            let start = Instant::now();
            parent.read(base_start + offset, result)?;
            if tokens > 0 {
                let accum = &mut sums[..size / 4];
                accum.fill(0.0);
                let incoming = &mut source_bytes[..size];
                for (u, start) in &mut sources {
                    u.data.read(*start + offset, incoming)?;
                    for ((sum, new), old) in accum
                        .iter_mut()
                        .zip(incoming.as_chunks::<4>().0)
                        .zip(result.as_chunks::<4>().0)
                    {
                        let got = f64::from(f32::from_le_bytes(*new));
                        if limit.is_some() {
                            let delta = got - f64::from(f32::from_le_bytes(*old));
                            u.norm += delta * delta;
                        }
                        // Keep the multiply and addition individually rounded, in
                        // the immutable contributor order used by the Node oracle.
                        *sum += got * u.weight as f64;
                    }
                    if limit.is_some_and(|maximum| !u.norm.is_finite() || u.norm > maximum) {
                        return Err(error(
                            ErrorCode::UpdateNormLimit,
                            "streamed update exceeds norm limit",
                        ));
                    }
                }
                for (chunk, sum) in result.as_chunks_mut::<4>().0.iter_mut().zip(accum) {
                    let value = (*sum / tokens as f64) as f32;
                    if !value.is_finite() {
                        return Err(error(
                            ErrorCode::Nonfinite,
                            "reduction produced a non-finite F32 value",
                        ));
                    }
                    *chunk = value.to_le_bytes();
                }
            }
            io.accumulation_ms += start.elapsed().as_secs_f64() * 1000.0;
            let start = Instant::now();
            output.write_all(result).map_err(io_error)?;
            io.serialization_ms += start.elapsed().as_secs_f64() * 1000.0;
        }
    }
    io.output_bytes = bytes;
    Ok(Reduction {
        order: contributors.iter().map(|u| u.id.clone()).collect(),
        weights: contributors.iter().map(|u| u.weight).collect(),
        total,
        bytes,
        frozen: contract.frozen,
        io,
    })
}
