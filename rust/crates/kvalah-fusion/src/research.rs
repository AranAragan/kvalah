//! CPU-reference research controls and offline sizing. Admission uses measured profiles separately.
use crate::error;
use kvalah_core::{ErrorCode, KvalahError, MAX_SAFE_INTEGER, Result};
use serde_json::{Value, json};
const MAX_COUNT: u64 = 10_000_000_000_000;

pub fn capabilities() -> Value {
    json!(["bounded-ffn", "engram", "mhc"].map(
        |id| json!({"id":id,"version":1,"mode":"cpu_reference","available_for_training":false})
    ))
}
pub fn engram_bucket(tokens: &[u32], order: usize, buckets: u32, seed: u32) -> Result<u32> {
    if !(2..=3).contains(&order) || tokens.len() != order || !(2..=1 << 30).contains(&buckets) {
        return Err(invalid());
    }
    let hash = tokens
        .iter()
        .flat_map(|t| t.to_le_bytes())
        .fold(0x811c9dc5 ^ seed, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x01000193)
        });
    Ok(hash % buckets)
}
fn invalid() -> KvalahError {
    error(ErrorCode::InvalidSchema, "invalid Fusion scale assumptions")
}
fn num(v: &Value, key: &str, default: Option<u64>, lo: u64, hi: u64) -> Result<u64> {
    let n = match v.get(key) {
        None => default,
        Some(x) => x.as_u64(),
    };
    n.filter(|n| (lo..=hi).contains(n)).ok_or_else(invalid)
}
fn mode<'a>(v: &'a Value, key: &str, default: &'a str) -> Result<&'a str> {
    v.get(key)
        .map_or(Ok(default), |x| x.as_str().ok_or_else(invalid))
}
fn groups<'a>(v: &'a Value, key: &str) -> Result<&'a [Value]> {
    match v.get(key) {
        None => Ok(&[]),
        Some(x) => x
            .as_array()
            .map(Vec::as_slice)
            .filter(|a| a.len() <= 128)
            .ok_or_else(invalid),
    }
}
fn bounded(n: u128) -> Result<u64> {
    u64::try_from(n)
        .ok()
        .filter(|n| *n <= MAX_SAFE_INTEGER)
        .ok_or_else(invalid)
}

pub fn scale(v: &Value) -> Result<Value> {
    if !v.is_object() {
        return Err(invalid());
    }
    let text = num(v, "text_parameters", None, 1, MAX_COUNT)?;
    let vision = num(v, "vision_parameters", Some(0), 0, MAX_COUNT)?;
    let router = num(v, "router", Some(0), 0, MAX_COUNT)?;
    let loop_params = num(v, "loop", Some(0), 0, MAX_COUNT)?;
    let mhc = num(v, "mhc", Some(0), 0, MAX_COUNT)?;
    let replicas = num(v, "replicas", Some(1), 1, 16)?;
    let adam = match mode(v, "optimizer", "adamw")? {
        "adamw" => true,
        "sgd" => false,
        _ => return Err(invalid()),
    };
    let meta = if v["int4_metadata_bytes_per_group"].is_null() {
        None
    } else {
        Some(num(v, "int4_metadata_bytes_per_group", None, 1, 64)?)
    };
    let (mut ffn, mut trainable, mut executed) = (0u64, 0u64, 0u64);
    for g in groups(v, "expert_groups")? {
        let width = num(g, "width", None, 1, 32768)?;
        let inner = num(g, "inner", None, 1, 32768)?;
        let layers = num(g, "layers", None, 1, 1024)?;
        let instances = num(g, "instances", None, 1, 4096)?;
        let active = num(g, "active", None, 0, instances)?;
        let passes = num(g, "passes", Some(1), 1, 4)?;
        let matrices = match mode(g, "training_mode", "full")? {
            "full" => 3,
            "down" => 1,
            "frozen" => 0,
            _ => return Err(invalid()),
        };
        let matrix = width * inner * layers;
        ffn += matrix * instances * 3;
        if ffn > MAX_COUNT {
            return Err(invalid());
        }
        trainable += matrix * instances * matrices;
        executed += matrix * active * passes * 3;
    }
    let (mut table, mut projections, mut accessed, mut projected) = (0u64, 0u64, 0u64, 0u64);
    let mut trained = Some(0u64);
    for g in groups(v, "engram_groups")? {
        let heads = num(g, "heads", None, 1, 64)?;
        let buckets = num(g, "buckets", None, 2, 1 << 30)?;
        let dimension = num(g, "dimension", None, 1, 4096)?;
        let width = num(g, "width", None, 1, 32768)?;
        let insertions = num(g, "insertions", Some(1), 1, 1024)?;
        let passes = num(g, "passes", Some(1), 1, 4)?;
        let rows = heads * buckets * insertions;
        let proj = (2 * heads * dimension * width + 1) * insertions;
        table += rows * dimension;
        if table > MAX_COUNT {
            return Err(invalid());
        }
        projections += proj;
        accessed += heads * dimension * insertions * passes;
        projected += proj * passes;
        if g["trained_rows"].is_null() {
            trained = None;
        } else {
            let n = num(g, "trained_rows", None, 0, rows)?;
            trained = trained.map(|t| t + n * dimension);
        }
    }
    let extra = router + loop_params + mhc;
    let unique = text + vision + ffn + table + projections + extra;
    if unique > MAX_COUNT {
        return Err(invalid());
    }
    let dense = trainable + projections + extra;
    let (mut raw, mut blocks) = (0, 0);
    for (n, dtype) in [
        (text + vision, mode(v, "backbone_dtype", "bf16")?),
        (ffn, mode(v, "expert_dtype", "fp32")?),
        (table, mode(v, "engram_dtype", "fp32")?),
        (projections + extra, "fp32"),
    ] {
        raw += match dtype {
            "bf16" | "fp16" => n * 2,
            "fp32" => n * 4,
            "int4" => {
                blocks += n.div_ceil(64);
                n.div_ceil(2)
            }
            _ => return Err(invalid()),
        };
    }
    let quant = if blocks == 0 {
        Some(0)
    } else {
        meta.map(|m| m * blocks)
    };
    let weights = quant.map(|m| raw + m);
    let rt = &v["runtime"];
    let buffers = if rt.is_null() {
        Value::Null
    } else {
        let context = num(rt, "context", None, 1, 1_048_576)? as u128;
        let batch = num(rt, "batch", None, 1, 1024)? as u128;
        let hidden = num(rt, "hidden_width", None, 1, 32768)? as u128;
        let kv = num(rt, "kv_width", None, 1, 32768)? as u128;
        let layers = num(rt, "logical_layers", None, 1, 4096)? as u128;
        let boundaries = num(rt, "boundaries", Some(0), 0, 1024)? as u128;
        let size = u128::from(num(rt, "activation_bytes", Some(2), 2, 4)?);
        if size == 3 {
            return Err(invalid());
        }
        let hidden_bytes = context * batch * hidden * size;
        let boundary = hidden_bytes * boundaries;
        json!({"kv_bytes":bounded(2*context*batch*kv*layers*size)?,"hidden_batch_bytes":bounded(hidden_bytes)?,
            "forward_boundary_bytes":bounded(boundary)?,"forward_backward_boundary_bytes":bounded(boundary*2)?})
    };
    Ok(
        json!({"schema":1,"classification":"ESTIMATED","parameters":{"unique":unique,"text":text,"vision":vision,"ffn":ffn,
        "engram_rows":table,"engram_projections":projections,"router":router,"loop":loop_params,"mhc":mhc,"dense_trainable":dense,"sparse_trainable":table},
        "per_token":{"ffn_executed":executed,"engram_lookup":accessed,"engram_projection_executed":projected},
        "bytes":{"weights_raw":raw,"quant_metadata":quant,"weights":weights,"replicated_weights":weights.map(|w|w*replicas),
        "dense_gradients_fp32":4*dense,"dense_optimizer":if adam{8*dense}else{0},"sparse_optimizer":if adam{trained.map(|t|8*t)}else{Some(0)},
        "sparse_optimizer_full_table":if adam{8*table}else{0}},"buffers":buffers}),
    )
}
