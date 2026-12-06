use super::{datasets, participation::domain, preparation, *};
use kvalah_core::ErrorCode;
use kvalah_fusion::registry::{ExpertKind, Spec, normalize};
use std::{collections::BTreeSet, io::Read};

const TOKENIZER: [&str; 7] = [
    "tokenizer.json",
    "tokenizer_config.json",
    "special_tokens_map.json",
    "chat_template.jinja",
    "chat_template.json",
    "tekken.json",
    "tokenizer.model",
];
const HEADER_LIMIT: u64 = 4 << 20;

fn headers(model: &preparation::Model, packed: bool) -> ApiResult<(u64, u64)> {
    let dir = Directory::open(&model.model_dir).map_err(bridge_error)?;
    let names = model
        .file_list
        .iter()
        .filter_map(|file| file["path"].as_str().or_else(|| file["name"].as_str()))
        .filter(|file| file.ends_with(".safetensors"))
        .collect::<Vec<_>>();
    if names.is_empty() || names.len() > 128 {
        return Err(domain(
            ErrorCode::ModelUnverified,
            "Verified weight shards are missing",
        ));
    }
    let mut unique = BTreeSet::new();
    let mut total = 0u64;
    let mut text = 0u64;
    for name in names {
        let mut file = dir.open_file(name).map_err(bridge_error)?;
        let size = file.metadata().map_err(|_| unavailable())?.len();
        let mut word = [0u8; 8];
        file.read_exact(&mut word).map_err(|_| invalid())?;
        let len = u64::from_le_bytes(word);
        if !(2..=HEADER_LIMIT.min(size.saturating_sub(8))).contains(&len) {
            return Err(invalid());
        }
        let mut raw = vec![0; len as usize];
        file.read_exact(&mut raw).map_err(|_| invalid())?;
        let raw = kvalah_protocol::canonical::canonical_json(
            &raw,
            kvalah_protocol::canonical::Limits {
                input_bytes: HEADER_LIMIT as usize,
                output_bytes: HEADER_LIMIT as usize,
                ..Default::default()
            },
        )
        .map_err(bridge_error)?;
        let schema: serde_json::Map<String, Value> =
            serde_json::from_slice(&raw).map_err(|_| invalid())?;
        let mut ranges = Vec::new();
        for (key, tensor) in schema {
            if key == "__metadata__" {
                continue;
            }
            if !unique.insert(key.clone()) {
                return Err(invalid());
            }
            let shape: Vec<u64> = decode(tensor["shape"].clone())?;
            let count = shape
                .iter()
                .try_fold(1u64, |n, x| n.checked_mul(*x))
                .filter(|n| *n > 0)
                .ok_or_else(invalid)?;
            let quantized =
                packed && tensor["dtype"] == "U32" && key.ends_with(".weight") && shape.len() == 2;
            let stride = match tensor["dtype"].as_str() {
                Some("F32") => 4,
                Some("BF16" | "F16") => 2,
                Some("F64") => 8,
                Some("U32") if quantized => 4,
                _ => {
                    return Err(domain(
                        ErrorCode::ModelUnverified,
                        "Unsupported backbone weight dtype",
                    ));
                }
            };
            let [start, end]: [u64; 2] = decode(tensor["data_offsets"].clone())?;
            if end.checked_sub(start) != count.checked_mul(stride) || end > size - len - 8 {
                return Err(invalid());
            }
            ranges.push((start, end));
            let logical = count
                .checked_mul(if quantized { 8 } else { 1 })
                .ok_or_else(invalid)?;
            total = total.checked_add(logical).ok_or_else(invalid)?;
            if [
                "model.language_model.",
                "language_model.",
                "model.layers.",
                "model.embed_tokens.",
                "model.norm.",
                "lm_head.",
            ]
            .iter()
            .any(|p| key.starts_with(p))
            {
                text = text.checked_add(logical).ok_or_else(invalid)?;
            }
        }
        ranges.sort_unstable();
        let mut cursor = 0;
        for (start, end) in ranges {
            if start != cursor {
                return Err(invalid());
            }
            cursor = end;
        }
        if cursor != size - len - 8 {
            return Err(invalid());
        }
    }
    if !(1..=kvalah_core::MAX_SAFE_INTEGER).contains(&total) {
        return Err(invalid());
    }
    Ok((total, text))
}

pub(super) fn inspect(model: &preparation::Model) -> ApiResult<Value> {
    if !model.architecture_ok {
        return Err(domain(
            ErrorCode::ModelUnverified,
            "Select an inspected model",
        ));
    }
    let file = model.model_dir.join("config.json");
    let cfg: Value =
        serde_json::from_slice(&datasets::read_file(&file, 1 << 20)?).map_err(|_| invalid())?;
    let t = cfg.get("text_config").unwrap_or(&cfg);
    let get = |key: &str, limit: u64| {
        t[key]
            .as_u64()
            .filter(|n| (1..=limit).contains(n))
            .ok_or_else(invalid)
    };
    let width = get("hidden_size", 32768)?;
    let heads = get("num_attention_heads", 4096)?;
    let dim = t["head_dim"].as_u64().unwrap_or(width / heads);
    let kv = get("num_key_value_heads", 4096)?
        .checked_mul(dim)
        .filter(|n| *n > 0 && *n <= 32768)
        .ok_or_else(invalid)?;
    let arch = json!({"layers":get("num_hidden_layers",1024)?,"width":width,"intermediate":get("intermediate_size",131072)?,
        "vocab":get("vocab_size",1048576)?,"context":get("max_position_embeddings",1048576)?,"kv_width":kv});
    let packed = model.variant_id == "mlx-4bit";
    if packed {
        let q = cfg
            .get("quantization")
            .unwrap_or(&cfg["quantization_config"]);
        if q["bits"] != 4
            || q["group_size"] != 64
            || q["mode"].as_str().is_some_and(|mode| mode != "affine")
        {
            return Err(domain(
                ErrorCode::ModelUnverified,
                "The selected MLX backbone needs affine 4-bit g64 weights",
            ));
        }
    }
    let (parameters, text) = headers(model, packed)?;
    let dir = Directory::open(&model.model_dir).map_err(bridge_error)?;
    let mut tokenizer = Sha256::new();
    let mut found = false;
    for name in TOKENIZER {
        if let Some(bytes) = dir.read(name, 64 << 20).map_err(bridge_error)? {
            tokenizer.update(name.as_bytes());
            tokenizer.update([0]);
            tokenizer.update(Sha256::digest(bytes));
            found = true;
        }
    }
    if !found {
        return Err(domain(
            ErrorCode::ModelUnverified,
            "Model tokenizer is missing",
        ));
    }
    let mut record = arch.clone();
    let mut wire = arch;
    wire["type"] = t["model_type"].clone();
    record["id"] = json!(model.files_digest);
    record["title"] = cfg["architectures"]
        .get(0)
        .cloned()
        .unwrap_or_else(|| t["model_type"].clone());
    record["parameters"] = json!(parameters);
    record["text_parameters"] = json!((text > 0).then_some(text));
    record["variant_id"] = json!(model.variant_id);
    record["provenance"] = json!(model.provenance);
    record["source_repo"] = if model.provenance == "verified" {
        model.pinned["source_repo"].clone()
    } else {
        Value::Null
    };
    record["source_revision"] = if model.provenance == "verified" {
        model.pinned["source_revision"].clone()
    } else {
        Value::Null
    };
    record["architecture_sha256"] = json!(datasets::digest_json(&wire)?);
    record["tokenizer_sha256"] = json!(Sha256Digest::from_bytes(tokenizer.finalize().into()));
    Ok(record)
}

pub(super) async fn inputs(coord: &Coordinator, prefs: &Preferences) -> ApiResult<Value> {
    let detected = if let Some(model) = prefs.setup.model.as_ref().filter(|m| m.architecture_ok) {
        let model = model.clone();
        let outcome = tokio::task::spawn_blocking(move || inspect(&model))
            .await
            .map_err(|_| unavailable())?;
        match outcome {
            Ok(value) => (value, None),
            Err(error) => (Value::Null, error.code.or(Some("MODEL_UNVERIFIED"))),
        }
    } else {
        (Value::Null, Some("MODEL_REQUIRED"))
    };
    let catalog = coord
        .desktop_fusion_inputs(detected.0["tokenizer_sha256"].as_str().map(str::to_owned))
        .await
        .map_err(bridge_error)?;
    let mut value = catalog;
    value["model"] = detected.0;
    value["reason"] = json!(detected.1);
    Ok(value)
}

#[derive(Clone, Deserialize)]
pub(super) struct Draft {
    pub model_id: Sha256Digest,
    pub dataset_id: String,
    #[serde(default)]
    pub dataset_ids: Option<Vec<String>>,
    pub key: String,
    pub name: String,
    pub domain: String,
    pub kind: ExpertKind,
    pub layers: Vec<u64>,
    pub rank: Option<u64>,
    pub alpha: Option<f64>,
    pub intermediate: Option<u64>,
    pub training_mode: Option<String>,
    pub training: Option<Training>,
}

pub(super) fn expert_tensors(
    kind: ExpertKind,
    selected: &BTreeSet<u64>,
    width: u64,
    rank: u64,
    inner: u64,
    mode: &str,
) -> (Vec<Value>, u64) {
    let mut elements = 0;
    let mut tensors = Vec::new();
    for layer in selected {
        let prefix = format!("layers.{layer}.fusion.");
        let sizes = match kind {
            ExpertKind::Ffn => vec![
                ("gate.weight", inner, width, mode == "full"),
                ("up.weight", inner, width, mode == "full"),
                ("down.weight", width, inner, true),
            ],
            ExpertKind::FfaLora | ExpertKind::Lora => vec![
                ("A", rank, width, kind == ExpertKind::Lora),
                ("B", width, rank, true),
            ],
        };
        for (suffix, rows, cols, trainable) in sizes {
            elements += rows * cols;
            tensors.push(json!({"name":format!("{prefix}{suffix}"),"shape":[rows,cols],"dtype":"F32","trainable":trainable}));
        }
    }
    (tensors, elements)
}

pub(super) fn spec(
    input: &Draft,
    model: &Value,
    manifest: &Value,
    hash: Sha256Digest,
) -> ApiResult<SpecInput> {
    if model["id"] != json!(input.model_id) {
        return Err(domain(
            ErrorCode::ModelRequired,
            "Select the detected backbone",
        ));
    }
    if !manifest["group_audit"].is_object()
        || manifest["tokenizer_hash"] != model["tokenizer_sha256"]
        || !manifest["license"].is_string()
    {
        return Err(domain(
            ErrorCode::DatasetInvalid,
            "An audited dataset with the same tokenizer is required",
        ));
    }
    let width = model["width"].as_u64().ok_or_else(invalid)?;
    let layers = model["layers"].as_u64().ok_or_else(invalid)?;
    let selected = input.layers.iter().copied().collect::<BTreeSet<_>>();
    let rank = input.rank.unwrap_or(8);
    let inner = input
        .intermediate
        .unwrap_or_else(|| model["intermediate"].as_u64().unwrap_or(512).min(512));
    let mode = input.training_mode.as_deref().unwrap_or("full");
    if selected.is_empty()
        || selected.iter().any(|layer| *layer >= layers)
        || !(1..=width.min(512)).contains(&rank)
        || !(1..=32768).contains(&inner)
        || !matches!(mode, "full" | "down")
    {
        return Err(invalid());
    }
    let (tensors, elements) = expert_tensors(input.kind, &selected, width, rank, inner, mode);
    let sha = input.model_id.to_string();
    let revision = model["source_revision"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("local-{}", &sha[..12]));
    let cuda = model["variant_id"] == "cuda-nf4";
    let runtimes = if cuda && model["source_revision"].is_string() {
        vec!["cuda-nf4", "mlx"]
    } else if cuda {
        vec!["cuda-nf4"]
    } else {
        vec!["torch-cpu"]
    };
    decode(
        json!({"key":input.key,"name":input.name,"domain":input.domain,"kind":input.kind,
        "layers":selected,"rank":rank,"alpha":input.alpha.unwrap_or(2.*rank as f64),"tensors":tensors,
        "base":{"revision":revision,"backbone_sha256":sha,"architecture_sha256":model["architecture_sha256"],
            "tokenizer_sha256":model["tokenizer_sha256"],"layers":layers,"width":width,"parameters":model["parameters"]},
        "dataset_sha256":hash,"license":manifest["license"],"runtimes":runtimes,"quantization":if cuda{"nf4"}else{"fp32"},
        "storage":if elements*4>32<<20{"file"}else{"buffer"},"training":input.training.as_ref().map(|v|json!(v))
            .unwrap_or_else(||json!({"optimizer":"adamw","lr":0.001,"local_steps":4,"grad_accum":1,"clip":1}))}),
    )
}

pub(super) async fn recommend(
    coord: &Coordinator,
    prefs: &Preferences,
    input: Value,
) -> ApiResult<Value> {
    let draft: Draft = decode(input)?;
    let portfolio = inputs(coord, prefs).await?;
    let model = &portfolio["model"];
    if model["id"] != json!(draft.model_id) {
        return Err(domain(
            ErrorCode::ModelUnverified,
            "Select the verified backbone",
        ));
    }
    let (selected, _) = coord
        .desktop_dataset(draft.dataset_id.clone())
        .await
        .map_err(bridge_error)?;
    let approved = draft
        .dataset_ids
        .clone()
        .unwrap_or_else(|| vec![draft.dataset_id.clone()]);
    if approved.len() > 16 || !approved.contains(&draft.dataset_id) {
        return Err(invalid());
    }
    let mut choices = portfolio["datasets"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .filter(|entry| {
            entry["id"]
                .as_str()
                .is_some_and(|id| approved.iter().any(|s| s == id))
                && entry["max_length"].as_u64() <= selected["max_length"].as_u64()
        })
        .collect::<Vec<_>>();
    choices.sort_by_key(|entry| {
        (
            std::cmp::Reverse(entry["max_length"].as_u64()),
            entry["id"].as_str(),
        )
    });
    let mut layers = draft.layers.clone();
    layers.sort_unstable();
    layers.dedup();
    if layers.is_empty() {
        return Err(invalid());
    }
    let ffn = draft.kind == ExpertKind::Ffn;
    let requested = if ffn {
        draft
            .intermediate
            .unwrap_or(model["intermediate"].as_u64().unwrap_or(512).min(512))
    } else {
        draft.rank.unwrap_or(8)
    };
    let dimensions = [
        requested,
        (requested / 2).max(1),
        (requested / 4).max(1),
        if ffn { 32 } else { 1 },
    ]
    .into_iter()
    .filter(|value| *value <= requested)
    .collect::<BTreeSet<_>>();
    if dimensions.is_empty() {
        return Err(invalid());
    }
    let n = layers.len();
    let counts = [n, (3 * n).div_ceil(4), n.div_ceil(2), n.div_ceil(4), 1]
        .into_iter()
        .collect::<BTreeSet<_>>();
    let mut shapes = counts
        .into_iter()
        .flat_map(|count| dimensions.iter().map(move |dim| (count, *dim)))
        .collect::<Vec<_>>();
    shapes.sort_by_key(|(count, dim)| std::cmp::Reverse((*count as u64 * dim, *count, *dim)));
    for row in choices {
        let id = string(row, "id")?;
        let (manifest, hash) = coord
            .desktop_dataset(id.to_owned())
            .await
            .map_err(bridge_error)?;
        let context = manifest["max_length"].as_u64().ok_or_else(invalid)?;
        for &(count, dim) in &shapes {
            let mut candidate = draft.clone();
            candidate.layers = layers[n - count..].to_vec();
            candidate.rank = (!ffn).then_some(dim);
            candidate.intermediate = ffn.then_some(dim);
            candidate.alpha = None;
            let normalized: Spec =
                normalize(spec(&candidate, model, &manifest, hash)?).map_err(bridge_error)?;
            let admitted = coord
                .desktop_size_expert(
                    normalized,
                    string(&manifest, "profile_id")?.to_owned(),
                    context,
                )
                .await
                .map_err(bridge_error)?;
            if !admitted.is_empty() {
                return Ok(
                    json!({"recommendation":{"dataset_id":id,"dataset_sha256":hash,"max_length":context,
                    "layers":candidate.layers,"rank":candidate.rank,"intermediate":candidate.intermediate,"devices":admitted}}),
                );
            }
        }
    }
    Ok(json!({"recommendation":null}))
}
