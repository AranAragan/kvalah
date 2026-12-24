//! Import the checked output of the external local converter. The Hub attests the
//! source bytes. The quantized output retains a separate local attestation.
use super::{
    model_assets::{self, REVISION, SOURCE},
    participation::domain,
    preparation::{self, OFFICIAL_PROFILE},
    *,
};
use kvalah_core::ErrorCode;
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::{hash_json, sha256},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Seek, SeekFrom},
    path::Path,
};

const MAX_JSON: u64 = 8 << 20;
const MAX_FILES: usize = 1024;
const VARIANT: &str = "mlx-4bit";

fn bad() -> ApiError {
    domain(
        ErrorCode::ConversionInvalid,
        "Conversion manifest, published source or output does not match the MLX profile",
    )
}

#[derive(Clone, Deserialize, Serialize)]
struct FileRecord {
    path: String,
    size: u64,
    sha256: Sha256Digest,
}

#[derive(Clone, Deserialize)]
struct Request {
    manifest_file: PathBuf,
    source_dir: PathBuf,
    output_dir: PathBuf,
    reviewed: bool,
}

fn safe_path(path: &str) -> bool {
    path.len() <= 512
        && path.split('/').all(|part| {
            let upper = part
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            let numbered = upper
                .strip_prefix("COM")
                .or_else(|| upper.strip_prefix("LPT"))
                .is_some_and(|s| matches!(s.as_bytes(), [b'1'..=b'9']));
            !part.ends_with('.')
                && !matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !numbered
                && part
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        })
}

fn documentation(path: &str) -> bool {
    path.ends_with(".md") || matches!(path, "LICENSE" | "NOTICE")
}
fn model_data(path: &str) -> bool {
    documentation(path)
        || path.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext,
                "json" | "safetensors" | "model" | "tiktoken" | "txt" | "jinja"
            )
        })
}

fn records(input: &Value) -> ApiResult<BTreeMap<String, FileRecord>> {
    let records: Vec<FileRecord> = serde_json::from_value(input.clone()).map_err(|_| bad())?;
    if records.is_empty() || records.len() > MAX_FILES {
        return Err(bad());
    }
    let mut names = BTreeSet::new();
    let mut files = BTreeMap::new();
    for f in records {
        if !safe_path(&f.path) || f.size > 32 << 30 || !names.insert(f.path.to_ascii_lowercase()) {
            return Err(bad());
        }
        files.insert(f.path.clone(), f);
    }
    Ok(files)
}

fn inventory(
    dir: &Directory,
    nesting: usize,
    prefix: &str,
    names: &mut BTreeSet<String>,
    files: &mut BTreeSet<String>,
) -> ApiResult<()> {
    if nesting > 16 {
        return Err(bad());
    }
    for (name, kind) in dir.entries().map_err(bridge_error)? {
        if kind == "link" {
            return Err(bad());
        }
        if name.starts_with('.') {
            continue;
        }
        let path = format!("{prefix}{name}");
        if !safe_path(&path) || !names.insert(path.to_ascii_lowercase()) || names.len() > MAX_FILES
        {
            return Err(bad());
        }
        match kind {
            "file" => {
                files.insert(path);
            }
            "directory" => inventory(
                &dir.child(&name, false).map_err(bridge_error)?,
                nesting + 1,
                &format!("{path}/"),
                names,
                files,
            )?,
            _ => return Err(bad()),
        }
    }
    Ok(())
}

fn members(dir: &Directory) -> ApiResult<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    inventory(dir, 0, "", &mut BTreeSet::new(), &mut files)?;
    Ok(files)
}

fn open(root: &Path, name: &str) -> ApiResult<std::fs::File> {
    if !safe_path(name) {
        return Err(bad());
    }
    let mut dir = Directory::open(root).map_err(bridge_error)?;
    let mut path = name.split('/').peekable();
    while let Some(part) = path.next() {
        if path.peek().is_none() {
            return dir.open_file(part).map_err(bridge_error);
        }
        dir = dir.child(part, false).map_err(bridge_error)?;
    }
    Err(bad())
}

fn small(file: std::fs::File) -> ApiResult<Vec<u8>> {
    let mut out = Vec::new();
    file.take(MAX_JSON + 1)
        .read_to_end(&mut out)
        .map_err(|_| bad())?;
    if out.len() as u64 > MAX_JSON {
        return Err(bad());
    }
    Ok(out)
}

fn json_document(bytes: &[u8]) -> ApiResult<Value> {
    let canonical = canonical_json(bytes, Limits::default()).map_err(|_| bad())?;
    let value: Value = serde_json::from_slice(&canonical).map_err(|_| bad())?;
    if !value.is_object() {
        return Err(bad());
    }
    Ok(value)
}

fn checked_json(root: &Path, files: &BTreeMap<String, FileRecord>, name: &str) -> ApiResult<Value> {
    let bytes = small(open(root, name)?)?;
    if files.get(name).map(|f| f.sha256) != Some(sha256(&bytes)) {
        return Err(bad());
    }
    json_document(&bytes)
}

fn quant(q: &Value) -> bool {
    q["bits"] == 4 && q["group_size"] == 64 && (q["mode"].is_null() || q["mode"] == "affine")
}

fn architecture(source: &Value, out: &Value) -> ApiResult<Value> {
    let a = &source["text_config"];
    let b = &out["text_config"];
    let fields = [
        "model_type",
        "hidden_size",
        "num_hidden_layers",
        "num_attention_heads",
        "num_key_value_heads",
        "head_dim",
        "vocab_size",
        "intermediate_size",
    ];
    if source["dtype"] != "bfloat16"
        || source["model_type"] != "mistral3"
        || out["model_type"] != source["model_type"]
        || source["architectures"] != out["architectures"]
        || !preparation::architecture_matches(OFFICIAL_PROFILE, b)
        || fields
            .iter()
            .any(|k| a[k] != b[k] || (*k != "model_type" && b[k].as_u64().is_none_or(|v| v == 0)))
        || [
            "model_type",
            "hidden_size",
            "intermediate_size",
            "num_hidden_layers",
            "num_attention_heads",
            "head_dim",
            "patch_size",
            "num_channels",
            "image_size",
        ]
        .iter()
        .any(|k| source["vision_config"][k] != out["vision_config"][k])
    {
        return Err(bad());
    }
    let q = &out["quantization"];
    if !quant(q) || q.get("quant_method").is_some() {
        return Err(bad());
    }
    if !out["quantization_config"].is_null() {
        let mut first = q.clone();
        first["mode"] = json!("affine");
        let mut other = out["quantization_config"].clone();
        if !quant(&other) || other.get("quant_method").is_some() {
            return Err(bad());
        }
        other["mode"] = json!("affine");
        if first != other {
            return Err(bad());
        }
    }
    let mut value = Value::Object(
        fields
            .into_iter()
            .map(|k| (k.into(), b[k].clone()))
            .collect(),
    );
    value["outer_model_type"] = out["model_type"].clone();
    Ok(value)
}

fn headers(file: &mut std::fs::File, size: u64) -> ApiResult<Value> {
    let mut prefix = [0; 8];
    file.read_exact(&mut prefix).map_err(|_| bad())?;
    let count = u64::from_le_bytes(prefix);
    if !(2..=MAX_JSON).contains(&count) || size < 8 + count {
        return Err(bad());
    }
    let mut bytes = vec![0; count as usize];
    file.read_exact(&mut bytes).map_err(|_| bad())?;
    let header = json_document(&bytes)?;
    let mut ranges = Vec::new();
    let map = header.as_object().ok_or_else(bad)?;
    if map.len() > 8192 {
        return Err(bad());
    }
    for (key, value) in map {
        if key == "__metadata__" {
            continue;
        }
        let width = match value["dtype"].as_str() {
            Some("BOOL" | "U8" | "I8") => 1_u64,
            Some("I16" | "U16" | "F16" | "BF16") => 2,
            Some("I32" | "U32" | "F32") => 4,
            Some("I64" | "U64" | "F64") => 8,
            _ => return Err(bad()),
        };
        let dims = value["shape"]
            .as_array()
            .filter(|s| s.len() <= 8)
            .ok_or_else(bad)?;
        let offsets = value["data_offsets"]
            .as_array()
            .filter(|s| s.len() == 2)
            .ok_or_else(bad)?;
        let start = offsets[0].as_u64().ok_or_else(bad)?;
        let end = offsets[1].as_u64().ok_or_else(bad)?;
        let expected = dims
            .iter()
            .try_fold(width, |n, d| n.checked_mul(d.as_u64()?))
            .ok_or_else(bad)?;
        if end.checked_sub(start) != Some(expected) || end > size - 8 - count {
            return Err(bad());
        }
        ranges.push((start, end));
    }
    ranges.sort_unstable();
    let mut end = 0;
    for (lo, hi) in ranges {
        if lo != end {
            return Err(bad());
        }
        end = hi;
    }
    if end != size - 8 - count {
        return Err(bad());
    }
    Ok(header)
}

fn verify_file(
    root: &Path,
    record: &FileRecord,
    git: bool,
    header: bool,
    stop: &CancellationToken,
) -> ApiResult<(Option<String>, Option<Value>)> {
    let mut file = open(root, &record.path)?;
    let before = file.metadata().map_err(|_| bad())?;
    if before.len() != record.size {
        return Err(bad());
    }
    let tensor = if header {
        let fields = headers(&mut file, record.size)?;
        file.seek(SeekFrom::Start(0)).map_err(|_| bad())?;
        Some(fields)
    } else {
        None
    };
    let mut sha = Sha256::new();
    let mut oid = git.then(|| ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY));
    if let Some(o) = &mut oid {
        o.update(format!("blob {}\0", record.size).as_bytes());
    }
    let mut buffer = vec![0; 1 << 20];
    let mut total = 0;
    loop {
        if stop.is_cancelled() {
            return Err(domain(ErrorCode::Stopped, "Model verification cancelled"));
        }
        let count = file.read(&mut buffer).map_err(|_| bad())?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > record.size {
            return Err(bad());
        }
        sha.update(&buffer[..count]);
        if let Some(o) = &mut oid {
            o.update(&buffer[..count]);
        }
    }
    if total != record.size
        || file.metadata().map_err(|_| bad())?.modified().ok() != before.modified().ok()
        || Sha256Digest::from_bytes(sha.finalize().into()) != record.sha256
    {
        return Err(bad());
    }
    Ok((
        oid.map(|o| {
            o.finish()
                .as_ref()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        }),
        tensor,
    ))
}

fn verify(
    request: Request,
    data: Value,
    manifest: Sha256Digest,
    hub: Value,
    stop: &CancellationToken,
) -> ApiResult<(Sha256Digest, Value)> {
    if data["source_repo"] != SOURCE
        || data["source_revision"] != REVISION
        || !quant(&data["quantization"])
        || hub["sha"] != REVISION
        || !hub["id"]
            .as_str()
            .or_else(|| hub["modelId"].as_str())
            .is_some_and(|id| id.eq_ignore_ascii_case(SOURCE))
    {
        return Err(bad());
    }
    let source_files = records(&data["source_files"])?;
    let output_files = records(&data["output_files"])?;
    let src = members(&Directory::open(&request.source_dir).map_err(bridge_error)?)?;
    let out = members(&Directory::open(&request.output_dir).map_err(bridge_error)?)?;
    if out.len() != output_files.len()
        || out
            .iter()
            .any(|name| !output_files.contains_key(name) || !model_data(name))
        || !out.contains("config.json")
        || !out.iter().any(|name| name.ends_with(".safetensors"))
    {
        return Err(bad());
    }
    let mut expected = BTreeMap::new();
    for row in hub["siblings"]
        .as_array()
        .filter(|s| s.len() <= MAX_FILES)
        .ok_or_else(bad)?
    {
        if let Some(name) = row["rfilename"]
            .as_str()
            .filter(|n| *n != "consolidated.safetensors" && safe_path(n) && model_data(n))
            && expected.insert(name, row).is_some()
        {
            return Err(bad());
        }
    }
    if !expected.contains_key("config.json")
        || !expected.keys().any(|name| name.ends_with(".safetensors"))
    {
        return Err(bad());
    }
    let mut published = Vec::new();
    for (name, row) in &expected {
        if documentation(name) && !source_files.contains_key(*name) && !src.contains(*name) {
            continue;
        }
        let f = source_files
            .get(*name)
            .filter(|f| src.contains(*name) && row["size"].as_u64() == Some(f.size))
            .ok_or_else(bad)?;
        let git = row["lfs"].is_null();
        let (blob, _) = verify_file(&request.source_dir, f, git, false, stop)?;
        if git && row["blobId"].as_str() != blob.as_deref()
            || !git
                && row["lfs"]["sha256"]
                    .as_str()
                    .or_else(|| row["lfs"]["oid"].as_str())
                    != Some(f.sha256.to_string().as_str())
        {
            return Err(bad());
        }
        published.push(json!({"path":name,"size":f.size,"sha256":f.sha256,"publisher_hash":{"kind":if git{"git_blob_sha1"}else{"lfs_sha256"},
            "value":blob.unwrap_or_else(||f.sha256.to_string())}}));
    }
    if published.len() != source_files.len()
        || src.iter().any(|s| !expected.contains_key(s.as_str()))
    {
        return Err(bad());
    }
    let original = checked_json(&request.source_dir, &source_files, "config.json")?;
    let output = checked_json(&request.output_dir, &output_files, "config.json")?;
    let arch = architecture(&original, &output)?;
    let source_index = checked_json(
        &request.source_dir,
        &source_files,
        "model.safetensors.index.json",
    )?;
    for name in [
        "config.json",
        "tokenizer_config.json",
        "processor_config.json",
        "preprocessor_config.json",
    ] {
        if !output_files.contains_key(name) {
            continue;
        }
        let cfg = checked_json(&request.output_dir, &output_files, name)?;
        if [
            "auto_map",
            "custom_pipelines",
            "model_file",
            "dflash_config",
            "quantize_activations",
        ]
        .iter()
        .any(|k| !cfg[k].is_null() && cfg[k] != false)
            || !cfg["text_config"]["auto_map"].is_null()
            || !cfg["text_config"]["ple_storage"].is_null()
        {
            return Err(bad());
        }
    }
    let mut tensors = BTreeMap::new();
    let mut index = BTreeMap::new();
    for file in output_files.values() {
        let weight = file.path.ends_with(".safetensors");
        if weight && (file.path.contains('/') || file.path == "consolidated.safetensors") {
            return Err(bad());
        }
        if let (_, Some(Value::Object(header))) =
            verify_file(&request.output_dir, file, false, weight, stop)?
        {
            for (name, value) in header {
                if name != "__metadata__" {
                    if tensors.insert(name.clone(), value).is_some() {
                        return Err(bad());
                    }
                    index.insert(name, file.path.clone());
                }
            }
        }
    }
    for layer in 0..26 {
        for (projection, width) in [("q_proj", 4096), ("v_proj", 1024)] {
            let target = format!("layers.{layer}.self_attn.{projection}");
            let module = format!("language_model.model.{target}");
            for key in [&module, &format!("model.{target}")] {
                if let Some(override_q) = output["quantization"].get(key)
                    && !quant(override_q)
                {
                    return Err(bad());
                }
            }
            for part in ["weight", "scales", "biases"] {
                let t = tensors.get(&format!("{module}.{part}")).ok_or_else(bad)?;
                if part == "weight" && (t["dtype"] != "U32" || t["shape"] != json!([width, 384]))
                    || part != "weight"
                        && (!matches!(t["dtype"].as_str(), Some("F16" | "BF16" | "F32"))
                            || t["shape"] != json!([width, 48]))
                {
                    return Err(bad());
                }
            }
        }
    }
    let mut weights = source_index["weight_map"]
        .as_object()
        .ok_or_else(bad)?
        .keys()
        .filter(|n| n.starts_with("language_model."))
        .peekable();
    if weights.peek().is_none() || weights.any(|name| !tensors.contains_key(name)) {
        return Err(bad());
    }
    if output_files.contains_key("model.safetensors.index.json")
        && checked_json(
            &request.output_dir,
            &output_files,
            "model.safetensors.index.json",
        )?["weight_map"]
            != json!(index)
    {
        return Err(bad());
    }
    let entries = output_files.values().collect::<Vec<_>>();
    let files_digest = hash_json(
        &serde_json::to_vec(&entries).map_err(|_| bad())?,
        Limits::default(),
    )
    .map_err(bridge_error)?;
    let tensor_schema = kvalah_fusion::aggregation::ComputeProfile::Ministral3b
        .specs()
        .into_iter()
        .map(|t| (t.name, json!(t.shape)))
        .collect::<serde_json::Map<_, _>>();
    let schema = json!({"profile":OFFICIAL_PROFILE,"rank":8,"alpha":16,"schema":tensor_schema,"layout":"torch:A[r,in],B[out,r];le-f32"});
    let schema_hash = hash_json(
        &serde_json::to_vec(&schema).map_err(|_| bad())?,
        Limits::default(),
    )
    .map_err(bridge_error)?;
    let proof = json!({"format":"kvalah-mlx-conversion/1","profile_id":OFFICIAL_PROFILE,"variant_id":VARIANT,"files_digest":files_digest,"schema_hash":schema_hash,
        "source":{"status":"official_revision_verified","repo":SOURCE,"revision":REVISION,"files":published},
        "conversion":{"status":"local_attestation","publisher_signed":false,"admin_reviewed":true,"verified_at":clock(),
            "manifest_sha256":manifest,"output_files":entries,"architecture":arch,"quantization":{"mode":"affine","bits":4,"group_size":64}}});
    Ok((files_digest, proof))
}

pub(super) async fn register(
    app: &App,
    state: &Inner,
    lab: &Lab,
    input: Value,
) -> ApiResult<Value> {
    let (_, hash, proof) = verify_import(app, &state.preferences.setup.profile_id, input).await?;
    persist(&lab.coordinator, hash, proof).await
}

pub(super) async fn verify_import(
    app: &App,
    profile: &str,
    input: Value,
) -> ApiResult<(PathBuf, Sha256Digest, Value)> {
    let mut request: Request = decode(input)?;
    if !request.reviewed
        || profile != OFFICIAL_PROFILE
        || ![
            &request.manifest_file,
            &request.source_dir,
            &request.output_dir,
        ]
        .into_iter()
        .all(|p| p.is_absolute())
    {
        return Err(bad());
    }
    for root in [&mut request.source_dir, &mut request.output_dir] {
        Directory::open(root).map_err(bridge_error)?;
        *root = root.canonicalize().map_err(|_| bad())?;
    }
    let name = request
        .manifest_file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(bad)?
        .to_owned();
    let parent = request
        .manifest_file
        .parent()
        .ok_or_else(bad)?
        .canonicalize()
        .map_err(|_| bad())?;
    request.manifest_file = parent.join(&name);
    if request.source_dir.starts_with(&request.output_dir)
        || request.output_dir.starts_with(&request.source_dir)
        || [&request.source_dir, &request.output_dir]
            .into_iter()
            .any(|root| request.manifest_file.starts_with(root))
    {
        return Err(bad());
    }
    let raw = small(open(&parent, &name)?)?;
    let m = json_document(&raw)?;
    if m["source_repo"] != SOURCE || m["source_revision"] != REVISION || !quant(&m["quantization"])
    {
        return Err(bad());
    }
    let stop = app.shutdown.child_token();
    let hub = model_assets::metadata(
        &format!("https://huggingface.co/api/models/{SOURCE}/revision/{REVISION}?blobs=true"),
        &stop,
    )
    .await
    .map_err(|_| {
        domain(
            ErrorCode::ConversionSourceUnavailable,
            "Pinned BF16 publisher inventory is unavailable",
        )
    })?;
    let manifest = sha256(&raw);
    let output = request.output_dir.clone();
    let (hash, proof) =
        tokio::task::spawn_blocking(move || verify(request, m, manifest, hub, &stop))
            .await
            .map_err(|_| unavailable())??;
    Ok((output, hash, proof))
}

async fn persist(coordinator: &Coordinator, hash: Sha256Digest, proof: Value) -> ApiResult<Value> {
    let mut result = coordinator
        .desktop_register_variant(
            OFFICIAL_PROFILE.into(),
            VARIANT.into(),
            hash,
            "locally_attested".into(),
            json!({"local_conversion":proof}),
        )
        .await
        .map_err(bridge_error)?;
    result["manifest"] = json!({"local_conversion":proof});
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fixture_record(root: &Path, name: &str, stop: &CancellationToken) -> Value {
        let size = root.join(name).metadata().unwrap().len();
        json!({"path":name,"size":size,"sha256":model_assets::file_hash(&root.join(name),size,true,stop).unwrap()})
    }

    #[tokio::test]
    async fn verifies_the_mlx_inventory_and_distinguishes_source_proof_from_local_conversion() {
        let tmp = kvalah_platform::private_tempdir().unwrap();
        let source = tmp.path().join("source");
        let output = tmp.path().join("output");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&output).unwrap();
        let stop = CancellationToken::new();
        let original = json!({"model_type":"mistral3","dtype":"bfloat16","architectures":["Mistral3ForConditionalGeneration"],
            "text_config":{"model_type":"ministral3","hidden_size":3072,"num_hidden_layers":26,"num_attention_heads":32,
                "num_key_value_heads":8,"head_dim":128,"intermediate_size":8192,"vocab_size":131072}});
        let mut converted = original.clone();
        converted["quantization"] = json!({"bits":4,"group_size":64,"mode":"affine"});
        std::fs::write(source.join("config.json"), original.to_string()).unwrap();
        std::fs::write(output.join("config.json"), converted.to_string()).unwrap();
        std::fs::write(
            source.join("model.safetensors"),
            b"synthetic source proof bytes",
        )
        .unwrap();
        let mut header = serde_json::Map::new();
        let mut offset = 0;
        let mut weight_map = serde_json::Map::new();
        for layer in 0..26 {
            for (proj, width) in [("q_proj", 4096), ("v_proj", 1024)] {
                let base = format!("language_model.model.layers.{layer}.self_attn.{proj}");
                weight_map.insert(format!("{base}.weight"), json!("model.safetensors"));
                for (kind, cols, bytes, dtype) in [
                    ("weight", 384, 4, "U32"),
                    ("scales", 48, 2, "F16"),
                    ("biases", 48, 2, "F16"),
                ] {
                    let end = offset + width * cols * bytes;
                    header.insert(
                        format!("{base}.{kind}"),
                        json!({"dtype":dtype,"shape":[width,cols],"data_offsets":[offset,end]}),
                    );
                    offset = end;
                }
            }
        }
        std::fs::write(
            source.join("model.safetensors.index.json"),
            json!({"weight_map":weight_map}).to_string(),
        )
        .unwrap();
        let header = serde_json::to_vec(&header).unwrap();
        let mut out = std::fs::File::create(output.join("model.safetensors")).unwrap();
        out.write_all(&(header.len() as u64).to_le_bytes()).unwrap();
        out.write_all(&header).unwrap();
        out.set_len(8 + header.len() as u64 + offset as u64)
            .unwrap();
        drop(out);
        let descriptions = [
            "config.json",
            "model.safetensors",
            "model.safetensors.index.json",
        ];
        let source_files = descriptions.map(|name| fixture_record(&source, name, &stop));
        let output_files =
            ["config.json", "model.safetensors"].map(|name| fixture_record(&output, name, &stop));
        let remote=source_files.iter().map(|f| {
            let name=f["path"].as_str().unwrap();
            let size=f["size"].as_u64().unwrap();
            if name.ends_with(".safetensors") {json!({"rfilename":name,"size":size,"lfs":{"sha256":f["sha256"]}})}
            else {json!({"rfilename":name,"size":size,"blobId":model_assets::file_hash(&source.join(name),size,false,&stop).unwrap()})}
        }).collect::<Vec<_>>();
        let request = Request {
            manifest_file: tmp.path().join("manifest.json"),
            source_dir: source,
            output_dir: output.clone(),
            reviewed: true,
        };
        let manifest = json!({"source_repo":SOURCE,"source_revision":REVISION,"quantization":converted["quantization"],"source_files":source_files,"output_files":output_files});
        let hub = json!({"id":SOURCE,"sha":REVISION,"siblings":remote});
        let (hash, proof) = verify(
            request.clone(),
            manifest.clone(),
            sha256(b"local manifest"),
            hub.clone(),
            &stop,
        )
        .unwrap();
        assert_eq!(proof["source"]["status"], "official_revision_verified");
        assert_eq!(proof["conversion"]["status"], "local_attestation");
        assert_eq!(proof["conversion"]["publisher_signed"], false);
        let mut wrong_revision = hub.clone();
        wrong_revision["sha"] = json!("untrusted");
        assert!(
            verify(
                request.clone(),
                manifest.clone(),
                sha256(b"local manifest"),
                wrong_revision,
                &stop
            )
            .is_err()
        );
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let error = verify(
            request.clone(),
            manifest.clone(),
            sha256(b"local manifest"),
            hub.clone(),
            &cancelled,
        )
        .unwrap_err();
        assert_eq!(error.code, Some(ErrorCode::Stopped.name()));
        std::fs::write(output.join("config.json"), b"invalid altered bytes").unwrap();
        assert!(verify(request, manifest, sha256(b"local manifest"), hub, &stop).is_err());

        // Finish cleaning up the model inventory before opening a SQLite writer.
        tmp.close().unwrap();
        let tmp = kvalah_platform::private_tempdir().unwrap();
        let mut der = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        der.extend_from_slice(&[42; 32]);
        let identity =
            LabIdentity::from_pkcs8("proj-423456781234".into(), &STANDARD.encode(der)).unwrap();
        let profile = Profile::create(&tmp.path().join("coordinator"), Backend::Rust).unwrap();
        let coordinator = Coordinator::open(profile, identity, system_clock())
            .await
            .unwrap();
        let saved = persist(&coordinator, hash, proof).await;
        let catalog = coordinator.desktop_catalog().await;
        coordinator.close().await.unwrap();
        tmp.close().unwrap();

        let saved = saved.unwrap();
        let catalog = catalog.unwrap();
        assert_eq!(saved["provenance"], "locally_attested");
        assert_eq!(catalog["variants"][0]["files_digest"], json!(hash));
        assert_eq!(catalog["variants"][0]["provenance"], "locally_attested");
    }
}
