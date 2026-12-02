use crate::canonical::{self, JsString, Limits, ObjectOrder, Value};
use crate::hash::{io_failure, sha256_reader};
use kvalah_core::{ErrorCode, KvalahError, MAX_SAFE_INTEGER, Result, Sha256Digest};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    io::{Cursor, Read, Seek, SeekFrom, Write},
};

pub const MAX_HEADER: usize = 1 << 20;
pub const MAX_STREAM_BYTES: u64 = 32 * (1 << 30);
const BLOCK: usize = 64 << 10;
const MAX_TENSORS: usize = 8192;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Layout {
    Legacy,
    Fusion,
}

pub type Metadata = Vec<(String, String)>;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct TensorRange {
    pub name: String,
    pub shape: Vec<u64>,
    pub start: u64,
    pub bytes: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Header {
    pub metadata: Option<Metadata>,
    pub tensors: Vec<TensorRange>,
}

#[derive(Debug, Clone, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct TensorSpec {
    pub name: String,
    pub shape: Vec<u64>,
    pub dtype: String,
    pub trainable: bool,
}

#[derive(Debug)]
pub struct Tensor<'a> {
    pub name: &'a str,
    pub shape: &'a [u64],
    // Raw little-endian FP32 preserves negative zero and the other bits of frozen weights.
    pub data: &'a [u8],
}

#[derive(Debug, serde::Serialize, Eq, PartialEq)]
pub struct VerifiedTensorFile {
    pub sha256: Sha256Digest,
    pub frozen: Sha256Digest,
}

fn invalid(message: &'static str) -> KvalahError {
    KvalahError::new(ErrorCode::InvalidTensor, message)
}

fn too_large() -> KvalahError {
    KvalahError::new(
        ErrorCode::TooLarge,
        "tensor file exceeds its configured bounds",
    )
}

fn count_bytes(shape: &[u64], layout: Layout) -> Result<u64> {
    if shape.len() > 4
        || shape.iter().any(|n| *n > MAX_SAFE_INTEGER)
        || layout == Layout::Fusion && (shape.is_empty() || shape.contains(&0))
    {
        return Err(invalid("invalid F32 tensor shape"));
    }
    if shape.contains(&0) {
        return Ok(0);
    }
    shape
        .iter()
        .try_fold(4_u64, |bytes, &dim| bytes.checked_mul(dim))
        .filter(|bytes| *bytes <= MAX_SAFE_INTEGER)
        .ok_or_else(|| invalid("F32 shape byte length overflow"))
}

fn name_ok(name: &str, layout: Layout) -> bool {
    if name.is_empty() || name == "__metadata__" {
        return false;
    }
    // Never interpret a structure-bearing JavaScript property name as a tensor key.
    name.split('.').all(|component| {
        !matches!(component, "constructor" | "prototype" | "__proto__")
            && (layout == Layout::Legacy
                || !component.is_empty()
                    && component
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    })
}

fn json_number(value: &Value) -> Result<u64> {
    match value {
        Value::Number(n) if *n >= 0.0 && *n <= MAX_SAFE_INTEGER as f64 && n.fract() == 0.0 => {
            Ok(*n as u64)
        }
        _ => Err(invalid(
            "expected a non-negative safe integer in tensor header",
        )),
    }
}

fn parse_metadata(value: Value) -> Result<Metadata> {
    let Value::Object(mut pairs) = value else {
        return Err(invalid("metadata must map strings to strings"));
    };
    pairs.sort_by_key(|(key, _)| key.array_index().unwrap_or(u32::MAX));
    pairs
        .into_iter()
        .map(|(key, value)| {
            let Value::String(value) = value else {
                return Err(invalid("metadata must map strings to strings"));
            };
            Ok((
                key.text().map_err(|_| invalid("invalid metadata key"))?,
                value
                    .text()
                    .map_err(|_| invalid("invalid metadata value"))?,
            ))
        })
        .collect()
}

fn parse_range(
    fields: Value,
    name: String,
    base: u64,
    len: u64,
    layout: Layout,
) -> Result<TensorRange> {
    let Value::Object(fields) = fields else {
        return Err(invalid("invalid tensor entry"));
    };
    let field = |name: &str| {
        fields
            .iter()
            .find(|(key, _)| key.0.iter().copied().eq(name.encode_utf16()))
            .map(|(_, value)| value)
    };
    if !matches!(field("dtype"), Some(Value::String(s)) if s.0 == [70, 51, 50]) {
        return Err(invalid("tensor dtype must be F32"));
    }
    let Some(Value::Array(dimensions)) = field("shape") else {
        return Err(invalid("missing tensor shape"));
    };
    if dimensions.len() > 4 {
        return Err(invalid("tensor rank exceeds four"));
    }
    let shape = dimensions
        .iter()
        .map(json_number)
        .collect::<Result<Vec<_>>>()?;
    let Some(Value::Array(offsets)) = field("data_offsets") else {
        return Err(invalid("missing offsets"));
    };
    let [a, b] = offsets.as_slice() else {
        return Err(invalid("expected two offsets"));
    };
    let start = json_number(a)?;
    let end = json_number(b)?;
    let bytes = count_bytes(&shape, layout)?;
    if end.checked_sub(start) != Some(bytes) || end > len {
        return Err(invalid("offsets do not match the F32 layout"));
    }
    let start = base
        .checked_add(start)
        .ok_or_else(|| invalid("tensor offset overflow"))?;
    Ok(TensorRange {
        name,
        shape,
        start,
        bytes,
    })
}

pub fn read_header(
    reader: &mut (impl Read + Seek),
    size: u64,
    layout: Layout,
    max_bytes: u64,
) -> Result<Header> {
    if size > max_bytes.min(MAX_STREAM_BYTES) {
        return Err(too_large());
    }
    if size < 10 {
        return Err(invalid("truncated tensor file"));
    }
    reader.seek(SeekFrom::Start(0)).map_err(io_failure)?;
    let mut prefix = [0; 8];
    reader.read_exact(&mut prefix).map_err(io_failure)?;
    let length = u64::from_le_bytes(prefix);
    if length < 2 || length > MAX_HEADER as u64 || length > size - 8 {
        return Err(invalid("invalid safetensors header length"));
    }
    let base = 8 + length;
    let mut bytes = vec![0; length as usize];
    reader.read_exact(&mut bytes).map_err(io_failure)?;
    let parsed = canonical::parse(
        &bytes,
        Limits {
            input_bytes: MAX_HEADER,
            output_bytes: MAX_HEADER,
            depth: 16,
            nodes: 128 << 10,
        },
    )
    .map_err(|_| invalid("safetensors header is not valid bounded UTF-8 JSON"))?;
    let Value::Object(mut fields) = parsed else {
        return Err(invalid("safetensors header must be an object"));
    };
    fields.sort_by_key(|(key, _)| key.array_index().unwrap_or(u32::MAX));
    let mut metadata = None;
    let mut tensors = Vec::new();
    for (name, fields) in fields {
        let name = name.text().map_err(|_| invalid("invalid tensor name"))?;
        if name == "__metadata__" {
            metadata = Some(parse_metadata(fields)?);
        } else {
            if !name_ok(&name, layout) || tensors.len() == MAX_TENSORS {
                return Err(invalid("invalid tensor name or excessive tensor count"));
            }
            tensors.push(parse_range(fields, name, base, size - base, layout)?);
        }
    }
    let mut by_offset: Vec<_> = tensors.iter().collect();
    by_offset.sort_by_key(|range| range.start);
    let mut cursor = base;
    for range in by_offset {
        if range.start != cursor {
            return Err(invalid("overlapping or sparse tensor ranges"));
        }
        cursor = cursor
            .checked_add(range.bytes)
            .ok_or_else(|| invalid("tensor range overflow"))?;
    }
    if cursor != size {
        return Err(invalid("tensor payload does not cover the file"));
    }
    Ok(Header { metadata, tensors })
}

pub fn header_from_bytes(input: &[u8], layout: Layout, max_bytes: u64) -> Result<Header> {
    read_header(
        &mut Cursor::new(input),
        input.len() as u64,
        layout,
        max_bytes,
    )
}

fn name_order(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.cmp(b)
    } else {
        a.encode_utf16().cmp(b.encode_utf16())
    }
}

fn tensor_header<'a>(
    descriptors: impl IntoIterator<Item = (&'a str, &'a [u64])>,
    layout: Layout,
    metadata: Option<&Metadata>,
) -> Result<(Vec<u8>, u64)> {
    let mut fields = Vec::new();
    if let Some(metadata) = metadata {
        if layout == Layout::Fusion {
            return Err(invalid("the dev.8 Fusion writer does not emit metadata"));
        }
        let mut seen = BTreeSet::new();
        let mut pairs = Vec::new();
        let mut text_bytes = 0_usize;
        for (name, value) in metadata {
            text_bytes = text_bytes
                .saturating_add(name.len())
                .saturating_add(value.len());
            if text_bytes > MAX_HEADER || pairs.len() == MAX_TENSORS {
                return Err(too_large());
            }
            if !seen.insert(name) {
                return Err(invalid("duplicate metadata key"));
            }
            pairs.push((
                JsString::from(name.as_str()),
                Value::String(JsString::from(value.as_str())),
            ));
        }
        fields.push(("__metadata__".into(), Value::Object(pairs)));
    }
    let mut offset = 0_u64;
    let mut name_bytes = 0_usize;
    let mut previous = None;
    for (name, shape) in descriptors {
        name_bytes = name_bytes.saturating_add(name.len());
        if name_bytes > MAX_HEADER || fields.len() > MAX_TENSORS {
            return Err(too_large());
        }
        if !name_ok(name, layout) || previous == Some(name) {
            return Err(invalid("invalid or duplicate tensor name"));
        }
        previous = Some(name);
        let end = offset
            .checked_add(count_bytes(shape, layout)?)
            .filter(|n| *n <= MAX_STREAM_BYTES)
            .ok_or_else(too_large)?;
        fields.push((
            JsString::from(name),
            Value::Object(vec![
                ("dtype".into(), Value::String("F32".into())),
                (
                    "shape".into(),
                    Value::Array(shape.iter().map(|n| Value::Number(*n as f64)).collect()),
                ),
                (
                    "data_offsets".into(),
                    Value::Array(vec![
                        Value::Number(offset as f64),
                        Value::Number(end as f64),
                    ]),
                ),
            ]),
        ));
        offset = end;
    }
    let mut header =
        canonical::stringify(&Value::Object(fields), ObjectOrder::Javascript, MAX_HEADER)?;
    // The legacy writer rounds the JS string's UTF-16 length, not the UTF-8 byte count.
    let js_len = std::str::from_utf8(&header)
        .map_err(|_| invalid("could not encode tensor header"))?
        .encode_utf16()
        .count();
    let padding = (8 - js_len % 8) % 8;
    let padded = header
        .len()
        .checked_add(padding)
        .filter(|n| *n <= MAX_HEADER)
        .ok_or_else(too_large)?;
    header.resize(padded, b' ');
    let total = 8 + padded as u64 + offset;
    if total > MAX_STREAM_BYTES {
        return Err(too_large());
    }
    let mut bytes = (padded as u64).to_le_bytes().to_vec();
    bytes.extend_from_slice(&header);
    Ok((bytes, total))
}

fn finite(bytes: &[u8]) -> Result<()> {
    for part in bytes.as_chunks::<4>().0 {
        if !f32::from_le_bytes([part[0], part[1], part[2], part[3]]).is_finite() {
            return Err(KvalahError::new(
                ErrorCode::Nonfinite,
                "non-finite F32 tensor data",
            ));
        }
    }
    Ok(())
}

pub fn write_tensors(
    mut writer: impl Write,
    tensors: &[Tensor<'_>],
    layout: Layout,
    metadata: Option<&Metadata>,
    max_bytes: u64,
) -> Result<()> {
    if tensors.len() > MAX_TENSORS || layout == Layout::Fusion && tensors.is_empty() {
        return Err(invalid("invalid tensor count"));
    }
    let mut ordered: Vec<_> = tensors.iter().collect();
    ordered.sort_unstable_by(|a, b| name_order(a.name, b.name));
    let (header, size) =
        tensor_header(ordered.iter().map(|t| (t.name, t.shape)), layout, metadata)?;
    if size > max_bytes {
        return Err(too_large());
    }
    for tensor in &ordered {
        if count_bytes(tensor.shape, layout)? != tensor.data.len() as u64 {
            return Err(invalid("tensor shape and payload do not match"));
        }
        finite(tensor.data)?;
    }
    writer.write_all(&header).map_err(io_failure)?;
    for tensor in ordered {
        writer.write_all(tensor.data).map_err(io_failure)?;
    }
    Ok(())
}

/// Write the canonical prefix and return the exact byte length including the
/// payload. The caller must supply the tensor bytes in canonical name order.
pub fn write_tensor_header(
    mut writer: impl Write,
    specs: &[TensorSpec],
    layout: Layout,
    metadata: Option<&Metadata>,
    max_bytes: u64,
) -> Result<u64> {
    if specs.len() > MAX_TENSORS || specs.is_empty() || specs.iter().any(|s| s.dtype != "F32") {
        return Err(invalid("invalid F32 tensor descriptors"));
    }
    let mut ordered: Vec<_> = specs.iter().collect();
    ordered.sort_unstable_by(|a, b| name_order(&a.name, &b.name));
    let (header, bytes) = tensor_header(
        ordered
            .iter()
            .map(|s| (s.name.as_str(), s.shape.as_slice())),
        layout,
        metadata,
    )?;
    if bytes > max_bytes {
        return Err(too_large());
    }
    writer.write_all(&header).map_err(io_failure)?;
    Ok(bytes)
}

pub fn verify_file(
    reader: &mut (impl Read + Seek),
    size: u64,
    layout: Layout,
    schema: Option<&[TensorSpec]>,
) -> Result<VerifiedTensorFile> {
    let header = read_header(reader, size, layout, MAX_STREAM_BYTES)?;
    let mut tensors: Vec<_> = header.tensors.iter().collect();
    tensors.sort_unstable_by(|a, b| name_order(&a.name, &b.name));
    let frozen_flags = if let Some(schema) = schema {
        let mut schema: Vec<_> = schema.iter().collect();
        schema.sort_unstable_by(|a, b| name_order(&a.name, &b.name));
        if schema.len() != tensors.len()
            || schema
                .iter()
                .zip(&tensors)
                .any(|(s, t)| s.name != t.name || s.shape != t.shape || s.dtype != "F32")
        {
            return Err(invalid("safetensors does not match the expected schema"));
        }
        schema.iter().map(|s| !s.trainable).collect::<Vec<_>>()
    } else {
        tensors.iter().map(|t| t.name.ends_with(".A")).collect()
    };
    let (frozen_header, _) = tensor_header(
        tensors
            .iter()
            .zip(&frozen_flags)
            .filter(|(_, frozen)| **frozen)
            .map(|(range, _)| (range.name.as_str(), range.shape.as_slice())),
        layout,
        None,
    )?;
    let mut hash = Sha256::new();
    hash.update(&frozen_header);
    let mut buffer = [0; BLOCK];
    for (tensor, is_frozen) in tensors.into_iter().zip(frozen_flags) {
        reader
            .seek(SeekFrom::Start(tensor.start))
            .map_err(io_failure)?;
        let mut remaining = tensor.bytes;
        while remaining != 0 {
            let count = remaining.min(BLOCK as u64) as usize;
            let block = &mut buffer[..count];
            reader.read_exact(block).map_err(io_failure)?;
            finite(block)?;
            if is_frozen {
                hash.update(block);
            }
            remaining -= count as u64;
        }
    }
    if reader.seek(SeekFrom::End(0)).map_err(io_failure)? != size {
        return Err(KvalahError::new(
            ErrorCode::HashMismatch,
            "safetensors length changed during verification",
        ));
    }
    reader.seek(SeekFrom::Start(0)).map_err(io_failure)?;
    let mut exact = reader.take(size);
    let sha256 = sha256_reader(&mut exact).map_err(io_failure)?;
    if exact.limit() != 0 {
        return Err(KvalahError::new(
            ErrorCode::HashMismatch,
            "safetensors length changed during hashing",
        ));
    }
    Ok(VerifiedTensorFile {
        sha256,
        frozen: Sha256Digest::from_bytes(hash.finalize().into()),
    })
}
