use super::{datasets, fusion_builder, participation::domain, *};
use kvalah_core::{ErrorCode, MAX_SAFE_INTEGER};
use kvalah_fusion::registry::{Spec, normalize};
use kvalah_protocol::tensors::{Layout, write_tensor_header};
use std::{
    fs::File,
    io::{BufWriter, Seek, Write},
};

const MAX_WEIGHT: u64 = 4 << 30;

fn initialize(expert_id: &str, spec: &Spec, mut file: File) -> ApiResult<File> {
    let hash = datasets::digest_json(&json!(expert_id))?;
    let mut seed = u32::from_be_bytes(hash.as_bytes()[..4].try_into().expect("digest prefix"));
    let mut output = BufWriter::with_capacity(64 << 10, &mut file);
    write_tensor_header(&mut output, &spec.tensors, Layout::Fusion, None, MAX_WEIGHT)
        .map_err(bridge_error)?;
    let mut tensors = spec.tensors.iter().collect::<Vec<_>>();
    tensors.sort_by_key(|t| &t.name);
    let mut block = [0; 64 << 10];
    for t in tensors {
        let width = *t.shape.last().ok_or_else(invalid)?;
        let scale = 2.0 / (width as f64).sqrt();
        let mut remaining = t.shape.iter().product::<u64>();
        let is_zero = t.name.ends_with(".B") || t.name.ends_with(".down.weight");
        while remaining > 0 {
            let values = remaining.min((block.len() / 4) as u64) as usize;
            let bytes = &mut block[..4 * values];
            if is_zero {
                bytes.fill(0);
            } else {
                for word in bytes.as_chunks_mut::<4>().0 {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    *word =
                        (((f64::from(seed) / 4_294_967_296.0 - 0.5) * scale) as f32).to_le_bytes();
                }
            }
            output.write_all(bytes).map_err(|_| unavailable())?;
            remaining -= values as u64;
        }
    }
    output.flush().map_err(|_| unavailable())?;
    drop(output);
    file.sync_all().map_err(|_| unavailable())?;
    file.rewind().map_err(|_| unavailable())?;
    Ok(file)
}

pub(super) async fn create(
    app: &App,
    coord: &Coordinator,
    prefs: &Preferences,
    input: Value,
) -> ApiResult<Value> {
    let draft: fusion_builder::Draft = decode(input)?;
    let builder = fusion_builder::inputs(coord, prefs).await?;
    let (manifest, hash) = coord
        .desktop_dataset(draft.dataset_id.clone())
        .await
        .map_err(bridge_error)?;
    let spec = normalize(fusion_builder::spec(
        &draft,
        &builder["model"],
        &manifest,
        hash,
    )?)
    .map_err(bridge_error)?;
    let id = id()?;
    let copy = id.clone();
    let stop = app.shutdown.child_token();
    let profile = app.profile.clone();
    let file = tokio::task::spawn_blocking(move || {
        if stop.is_cancelled() {
            return Err(unavailable());
        }
        let fence =
            crate::ownership::Lease::take(&profile, kvalah_scheduler::Workload::ModelLoading)
                .map_err(|_| unavailable())?;
        let temp = kvalah_platform::private_tempdir().map_err(|_| unavailable())?;
        let f = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(temp.path().join("initial.safetensors"))
            .map_err(|_| unavailable())?;
        let file = initialize(&copy, &spec, f);
        fence.quiesced().map_err(|_| unavailable())?;
        Ok::<_, ApiError>((temp, spec, file?))
    })
    .await
    .map_err(|_| unavailable())??;
    let (_temp, spec, file) = file;
    let result = coord
        .desktop_experts()
        .register_initialized(
            id,
            spec,
            file,
            Timestamp::try_from(clock()).map_err(bridge_error)?,
        )
        .await
        .map_err(bridge_error)?;
    serde_json::to_value(result).map_err(|_| ApiError::internal())
}

pub(super) async fn export(coord: &Coordinator, input: Value) -> ApiResult<Value> {
    let id = string(&input, "id")?.to_owned();
    let version = input["version"]
        .as_u64()
        .filter(|v| *v > 0)
        .ok_or_else(invalid)?;
    let path: PathBuf = decode(input["dir"].clone())?;
    if !path.is_absolute() {
        return Err(invalid());
    }
    let (envelope, source) = coord
        .desktop_export_expert(id, version)
        .await
        .map_err(bridge_error)?;
    let expert = &envelope["manifest"]["expert"];
    let hash = digest(&expert["checkpoint"], "hash")?;
    let stem = format!(
        "kvalah-{}-v{}-{}",
        string(expert, "key")?,
        version,
        &hash.to_string()[..12]
    );
    tokio::task::spawn_blocking(move || {
        let parent = Directory::open(&path).map_err(bridge_error)?;
        parent.create_directory(&stem).map_err(bridge_error)?;
        let dir = parent.child(&stem, false).map_err(bridge_error)?;
        let result = (|| {
            dir.create_verified("weights.safetensors", source, hash, MAX_WEIGHT)
                .map_err(bridge_error)?;
            dir.create(
                "manifest.json",
                &serde_json::to_vec_pretty(&envelope).map_err(|_| invalid())?,
            )
            .map_err(bridge_error)?;
            Ok(json!({"directory":path.join(&stem),"sha256":hash}))
        })();
        if result.is_err() {
            let _ = dir.remove("weights.safetensors");
            let _ = dir.remove("manifest.json");
            drop(dir);
            let _ = parent.remove_empty_directory(&stem);
        }
        result
    })
    .await
    .map_err(|_| unavailable())?
}

pub(super) async fn estimate(
    coord: &Coordinator,
    prefs: &Preferences,
    input: Value,
) -> ApiResult<Value> {
    let builder = fusion_builder::inputs(coord, prefs).await?;
    let model = &builder["model"];
    if model["id"].is_null() || input["model_id"] != model["id"] {
        return Err(domain(
            ErrorCode::ModelRequired,
            "Select the detected backbone",
        ));
    }
    let field = |key: &str| model[key].as_u64().ok_or_else(invalid);
    let dimensions = |key: &str, default: u64, min: u64, max: u64| {
        input
            .get(key)
            .map_or(Some(default), Value::as_u64)
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(invalid)
    };
    let layers = field("layers")?;
    let width = field("width")?;
    let base = field("parameters")? as u128;
    let model_context = field("context")?;
    let context = dimensions("context", model_context.min(256), 1, model_context)?;
    let count = dimensions("count", 0, 0, 4096)?;
    let top = dimensions("top_k", 1, 1, 4)?;
    let loop_args: LoopInput = decode(input.get("loop").cloned().unwrap_or_else(|| json!({})))?;
    let (start, end, passes) = (
        loop_args.start.unwrap_or(0),
        loop_args.end.unwrap_or(0),
        loop_args.passes.unwrap_or(1),
    );
    let mode = input["training_mode"].as_str().unwrap_or("full");
    if !matches!(top, 1 | 2 | 4)
        || !matches!(mode, "full" | "down")
        || !matches!(passes, 1..=4)
        || start > end
        || end > layers
        || passes > 1 && end == start
    {
        return Err(invalid());
    }
    let (selected, inner) = if count == 0 {
        (0, 0)
    } else {
        let layers_list: Vec<u64> = decode(input["layers"].clone())?;
        let selected = layers_list
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        if selected.is_empty() || selected.iter().any(|n| *n >= layers) {
            return Err(invalid());
        }
        (
            selected.len() as u128,
            dimensions("intermediate", 0, 1, 131072)? as u128,
        )
    };
    let width = width as u128;
    let count = count as u128;
    let gates = (passes - 1) as u128;
    let repeated = (layers + (passes - 1) * (end - start)) as u128;
    let overhead = count * selected * width + gates;
    let per_adapter = inner * width * selected;
    let all = base + overhead + 3 * per_adapter * count;
    let active = base + overhead + 3 * per_adapter * count.min(top as u128);
    let trainable = overhead + per_adapter * count * if mode == "full" { 3 } else { 1 };
    let integral = |n: u128| {
        u64::try_from(n)
            .ok()
            .filter(|n| *n <= MAX_SAFE_INTEGER)
            .ok_or_else(|| {
                domain(
                    ErrorCode::TooLarge,
                    "The exact architecture estimate exceeds the supported range",
                )
            })
    };
    Ok(
        json!({"classification":"ESTIMATED","parameters":integral(all)?,"active_upper_bound":integral(active)?,
        "trainable":integral(trainable)?,"logical_layers":integral(repeated)?,"fp32_trainable_bytes":integral(4*trainable)?,
        "adamw_state_bytes":integral(8*trainable)?,"fp16_checkpoint_bytes":integral(2*all)?,
        "gradient_bytes":integral(4*trainable)?,"hidden_state_bytes":integral(2*width*context as u128)?,
        "fp16_kv_bytes":integral(4*field("kv_width")? as u128*context as u128*repeated)?}),
    )
}
