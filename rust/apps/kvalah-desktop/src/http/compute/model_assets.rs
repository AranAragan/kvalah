use super::{
    participation::domain,
    preparation::{self, Model, OFFICIAL_PROFILE},
    *,
};
use kvalah_core::ErrorCode;
use std::{collections::BTreeMap, io::Read, path::Path};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

pub(super) const SOURCE: &str = "mistralai/Ministral-3-3B-Instruct-2512-BF16";
pub(super) const REVISION: &str = "ef287ce8b4b5f858eaf679e9d6402265beb8624f";
const MLX_REPO: &str = "mlx-community/Ministral-3-3B-Instruct-2512-4bit";
const MLX_REVISION: &str = "a962dcb09eee4169c890e544c9eb938f1113fdee";

pub(super) fn pin(profile: &str, variant: &str) -> Value {
    if profile != OFFICIAL_PROFILE {
        return Value::Null;
    }
    match variant {
        "cuda-nf4" => json!({"source_repo":SOURCE,"source_revision":REVISION}),
        "mlx-4bit" => json!({"source_repo":MLX_REPO,"source_revision":MLX_REVISION}),
        _ => Value::Null,
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Offer {
    pub id: String,
    pub kind: String,
    pub bytes: u64,
    pub total_bytes: u64,
    pub disk_bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Approval {
    pub id: String,
    pub bytes: u64,
}

#[derive(Clone, Debug)]
pub(super) struct Asset {
    pub name: String,
    pub size: u64,
    pub digest: String,
    pub lfs: bool,
    source: AssetSource,
}

#[derive(Clone, Debug)]
enum AssetSource {
    Https(String),
    Fixture(PathBuf),
}

#[derive(Clone)]
pub(super) struct Plan {
    pub id: String,
    pub files: Vec<Asset>,
    runtime: bool,
}

impl Plan {
    pub fn cache(&self) -> &'static str {
        if self.runtime { "wheels" } else { "models" }
    }
}

pub(super) fn safe_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let numbered = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']));
    !name.is_empty()
        && name.len() <= 220
        && !name.contains("..")
        && !name.ends_with('.')
        && !numbered
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.+-!".contains(&b))
}

fn model_file(name: &str) -> bool {
    safe_name(name)
        && (name.ends_with(".safetensors")
            || matches!(
                name,
                "config.json"
                    | "generation_config.json"
                    | "model.safetensors.index.json"
                    | "tokenizer.json"
                    | "tokenizer_config.json"
                    | "processor_config.json"
                    | "preprocessor_config.json"
                    | "special_tokens_map.json"
                    | "added_tokens.json"
                    | "vocab.json"
                    | "tekken.json"
                    | "chat_template.json"
                    | "tokenizer.model"
                    | "merges.txt"
                    | "chat_template.jinja"
            ))
}

fn hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) async fn trusted_get(
    url: &str,
    range: Option<String>,
    signal: &CancellationToken,
) -> ApiResult<reqwest::Response> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(90))
        .user_agent("kvalah-compute/0.3")
        .build()
        .map_err(|_| unavailable())?;
    let mut target = url::Url::parse(url).map_err(|_| invalid())?;
    for _ in 0..5 {
        let host = target.host_str().ok_or_else(invalid)?;
        if target.scheme() != "https"
            || !target.username().is_empty()
            || target.password().is_some()
            || target.port_or_known_default() != Some(443)
            || !(matches!(
                host,
                "huggingface.co"
                    | "files.pythonhosted.org"
                    | "download.pytorch.org"
                    | "download-r2.pytorch.org"
            ) || host.ends_with(".huggingface.co")
                || host.ends_with(".xethub.hf.co"))
        {
            return Err(domain(
                ErrorCode::ForbiddenScope,
                "Untrusted Compute artifact host",
            ));
        }
        let mut request = client.get(target.clone());
        if let Some(range) = &range {
            request = request.header(reqwest::header::RANGE, range);
        }
        let response = tokio::select! {
            _=signal.cancelled()=>return Err(domain(ErrorCode::Stopped,"Artifact operation cancelled")),
            result=request.send()=>result.map_err(|_| unavailable())?,
        };
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|h| h.to_str().ok())
                .ok_or_else(unavailable)?;
            target = target.join(location).map_err(|_| unavailable())?;
        } else {
            return Ok(response);
        }
    }
    Err(unavailable())
}

pub(super) async fn metadata(url: &str, cancel: &CancellationToken) -> ApiResult<Value> {
    let mut response = trusted_get(url, None, cancel).await?;
    if matches!(response.status().as_u16(), 401 | 403) {
        return Err(domain(
            ErrorCode::ForbiddenScope,
            "The publisher denied access to this model",
        ));
    }
    if response.status() != reqwest::StatusCode::OK
        || response.headers().contains_key(reqwest::header::LINK)
    {
        return Err(unavailable());
    }
    let mut data = Vec::new();
    loop {
        let part = tokio::select! {_=cancel.cancelled()=>return Err(domain(ErrorCode::Stopped,"Metadata request cancelled")),
        result=response.chunk()=>result.map_err(|_| unavailable())?};
        let Some(part) = part else { break };
        if data.len() + part.len() > 8 << 20 {
            return Err(domain(ErrorCode::TooLarge, "Model inventory is too large"));
        }
        data.extend_from_slice(&part);
    }
    serde_json::from_slice(&data).map_err(|_| unavailable())
}

pub(super) fn file_hash(
    path: &Path,
    size: u64,
    lfs: bool,
    stop: &CancellationToken,
) -> ApiResult<String> {
    file_hashes(path, size, !lfs, stop).map(|(sha, oid)| oid.unwrap_or(sha))
}

fn file_hashes(
    path: &Path,
    size: u64,
    git: bool,
    stop: &CancellationToken,
) -> ApiResult<(String, Option<String>)> {
    if !path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() == size)
    {
        return Err(domain(
            ErrorCode::HashMismatch,
            "Artifact file size or type differs",
        ));
    }
    let parent = Directory::open(path.parent().ok_or_else(invalid)?).map_err(bridge_error)?;
    let mut file = parent
        .open_file(
            path.file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(invalid)?,
        )
        .map_err(bridge_error)?;
    let mut sha = ring::digest::Context::new(&ring::digest::SHA256);
    let mut oid = git.then(|| ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY));
    if let Some(oid) = &mut oid {
        oid.update(format!("blob {size}\0").as_bytes());
    }
    let mut buffer = vec![0; 128 << 10];
    let mut total = 0;
    loop {
        if stop.is_cancelled() {
            return Err(domain(ErrorCode::Stopped, "File verification cancelled"));
        }
        let count = file.read(&mut buffer).map_err(|_| unavailable())?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > size {
            return Err(domain(
                ErrorCode::HashMismatch,
                "Artifact grew during verification",
            ));
        }
        sha.update(&buffer[..count]);
        if let Some(oid) = &mut oid {
            oid.update(&buffer[..count]);
        }
    }
    if total != size {
        return Err(domain(
            ErrorCode::HashMismatch,
            "Artifact changed during verification",
        ));
    }
    Ok((
        Sha256Digest::from_bytes(sha.finish().as_ref().try_into().map_err(|_| invalid())?)
            .to_string(),
        oid.map(|o| {
            o.finish()
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        }),
    ))
}

fn read_published(tree: &Value, repo: &str, rev: &str) -> ApiResult<Vec<Asset>> {
    let rows = tree
        .as_array()
        .filter(|rows| rows.len() <= 512)
        .ok_or_else(invalid)?;
    let transformers = rows.iter().any(|row| {
        matches!(
            row["path"].as_str(),
            Some("model.safetensors" | "model.safetensors.index.json")
        )
    });
    let mut files = BTreeMap::new();
    for row in rows {
        let Some(name) = row["path"]
            .as_str()
            .filter(|n| model_file(n) && (!transformers || *n != "consolidated.safetensors"))
        else {
            continue;
        };
        if row["type"] != "file" {
            continue;
        }
        let lfs = !row["lfs"].is_null();
        let key = if lfs { &row["lfs"]["oid"] } else { &row["oid"] };
        let digest = key
            .as_str()
            .filter(|s| hex(s, if lfs { 64 } else { 40 }))
            .ok_or_else(invalid)?;
        let size = row["size"]
            .as_u64()
            .filter(|n| *n > 0 && *n < 32 << 30)
            .ok_or_else(invalid)?;
        if lfs && row["lfs"]["size"].as_u64() != Some(size) {
            return Err(invalid());
        }
        let item = Asset {
            name: name.into(),
            size,
            digest: digest.into(),
            lfs,
            source: AssetSource::Https(format!(
                "https://huggingface.co/{repo}/resolve/{rev}/{name}"
            )),
        };
        if files.insert(name.to_ascii_lowercase(), item).is_some() {
            return Err(invalid());
        }
    }
    if !files.contains_key("config.json") || !files.keys().any(|n| n.ends_with(".safetensors")) {
        return Err(domain(
            ErrorCode::ModelRequired,
            "Published model inventory is incomplete",
        ));
    }
    Ok(files.into_values().collect())
}

async fn official_plan(profile: &str, variant: &str, stop: &CancellationToken) -> ApiResult<Plan> {
    let pin = pin(profile, variant);
    let repo = pin["source_repo"]
        .as_str()
        .ok_or_else(|| domain(ErrorCode::NotFound, "No published assets for this variant"))?;
    let rev = pin["source_revision"].as_str().ok_or_else(invalid)?;
    let response = metadata(
        &format!("https://huggingface.co/api/models/{repo}/tree/{rev}?recursive=true"),
        stop,
    )
    .await?;
    let files = read_published(&response, repo, rev)?;
    plan(&pin, files, false)
}

fn plan(binding: &Value, files: Vec<Asset>, runtime: bool) -> ApiResult<Plan> {
    let records = files
        .iter()
        .map(|f| json!({"path":f.name,"size":f.size,"hash":f.digest,"lfs":f.lfs}))
        .collect::<Vec<_>>();
    let encoded = serde_json::to_vec(&json!([binding, records])).map_err(|_| invalid())?;
    let id = Sha256Digest::from_bytes(Sha256::digest(encoded).into()).to_string();
    Ok(Plan { id, files, runtime })
}

pub(super) fn runtime_plan(app: &App, backend: &str) -> ApiResult<Plan> {
    let file = match (std::env::consts::OS, std::env::consts::ARCH, backend) {
        ("windows", "x86_64", "cuda") => "windows-cuda.json",
        ("macos", "aarch64", "mlx") => "macos-mlx.json",
        _ => {
            return Err(domain(
                ErrorCode::RuntimeRequired,
                "No managed Python environment for this platform and backend",
            ));
        }
    };
    let source = app
        .public
        .parent()
        .ok_or_else(unavailable)?
        .join("compute/runtime");
    let dir = Directory::open(&source).map_err(bridge_error)?;
    let manifest: Value = serde_json::from_slice(
        &dir.read(file, 128 << 10)
            .map_err(bridge_error)?
            .ok_or_else(unavailable)?,
    )
    .map_err(|_| invalid())?;
    let mut files = BTreeMap::new();
    for row in manifest["files"]
        .as_array()
        .filter(|r| !r.is_empty() && r.len() <= 128)
        .ok_or_else(invalid)?
    {
        let name = row["name"]
            .as_str()
            .filter(|n| safe_name(n) && n.ends_with(".whl"))
            .ok_or_else(invalid)?;
        let size = row["size"]
            .as_u64()
            .filter(|n| (1..=4 << 30).contains(n))
            .ok_or_else(invalid)?;
        let digest = row["hash"]
            .as_str()
            .filter(|s| hex(s, 64) && row["algorithm"] == "sha256")
            .ok_or_else(invalid)?;
        let url = row["url"]
            .as_str()
            .filter(|s| s.len() < 1024)
            .ok_or_else(invalid)?;
        if files
            .insert(
                name.to_ascii_lowercase(),
                Asset {
                    name: name.into(),
                    size,
                    digest: digest.into(),
                    lfs: true,
                    source: AssetSource::Https(url.into()),
                },
            )
            .is_some()
        {
            return Err(invalid());
        }
    }
    plan(&manifest, files.into_values().collect(), true)
}

pub(super) async fn download_plan(
    profile: &str,
    variant: &str,
    fixture: Option<PathBuf>,
    stop: &CancellationToken,
) -> ApiResult<Plan> {
    if profile != preparation::TEST_PROFILE {
        return official_plan(profile, variant, stop).await;
    }
    let source = fixture.ok_or_else(|| {
        domain(
            ErrorCode::ModelRequired,
            "No reusable lab model or fixture download asset",
        )
    })?;
    let stop = stop.clone();
    tokio::task::spawn_blocking(move || {
        let dir = Directory::open(&source).map_err(bridge_error)?;
        let mut files = Vec::new();
        for (name, kind) in dir.entries().map_err(bridge_error)? {
            if kind != "file" || !model_file(&name) {
                return Err(domain(
                    ErrorCode::ForbiddenScope,
                    "Fixture contains unsupported assets",
                ));
            }
            let path = source.join(&name);
            let size = path.symlink_metadata().map_err(|_| unavailable())?.len();
            if !(1..=16 << 20).contains(&size) || files.len() >= 32 {
                return Err(invalid());
            }
            files.push(Asset {
                name,
                size,
                digest: file_hash(&path, size, true, &stop)?,
                lfs: true,
                source: AssetSource::Fixture(path),
            });
        }
        files.sort_by(|a, b| a.name.cmp(&b.name));
        if !files.iter().any(|f| f.name == "config.json") {
            return Err(invalid());
        }
        plan(&json!({"kind":"synthetic-laboratory-model"}), files, false)
    })
    .await
    .map_err(|_| unavailable())?
}

pub(super) async fn check_provenance(
    model: &mut Model,
    profile: &str,
    stop: CancellationToken,
) -> ApiResult<()> {
    if profile == preparation::TEST_PROFILE {
        if !model.architecture_ok {
            return Err(domain(
                ErrorCode::ModelUnverified,
                "The fixture architecture is incompatible",
            ));
        }
        model.provenance = "unverified".into();
        model.provenance_check =
            json!({"verified":false,"status":"synthetic_fixture","at":clock()});
        return Ok(());
    }
    let assets = official_plan(profile, &model.variant_id, &stop).await?;
    let path = model.model_dir.clone();
    let selected = model.file_list.clone();
    let checks = tokio::task::spawn_blocking(move || {
        let mut checks = Vec::new();
        for asset in &assets.files {
            if stop.is_cancelled() {
                return Err(domain(ErrorCode::Stopped, "Provenance check cancelled"));
            }
            let observed = file_hashes(&path.join(&asset.name), asset.size, !asset.lfs, &stop)
                .is_ok_and(|(sha, oid)| {
                    oid.as_ref().unwrap_or(&sha) == &asset.digest
                        && selected.iter().any(|f| {
                            f["path"] == asset.name && f["sha256"] == sha && f["size"] == asset.size
                        })
                });
            checks.push(json!({"path":asset.name,"status":if observed{"match"}else{"mismatch"}}));
        }
        for value in &selected {
            if let Some(name) = value["path"].as_str()
                && model_file(name)
                && !assets.files.iter().any(|a| a.name == name)
            {
                checks.push(json!({"path":name,"status":"unexpected_model_file"}));
            }
        }
        Ok(checks)
    })
    .await
    .map_err(|_| unavailable())??;
    let verified = model.architecture_ok && checks.iter().all(|row| row["status"] == "match");
    model.provenance = if verified && model.variant_id == "cuda-nf4" {
        "verified"
    } else {
        "unverified"
    }
    .into();
    model.provenance_check = json!({"verified":verified,"repo":model.pinned["source_repo"],"revision":model.pinned["source_revision"],
        "mismatches":checks.into_iter().filter(|row|row["status"]!="match").take(20).collect::<Vec<_>>(),"at":clock()});
    Ok(())
}

pub(super) fn offer(root: &Path, plan: &Plan, stop: &CancellationToken) -> ApiResult<Offer> {
    let mut bytes = 0;
    let mut total = 0;
    let staging = root.join(format!("{}.partial", plan.id));
    let verified = root.join(&plan.id);
    for file in &plan.files {
        if stop.is_cancelled() {
            return Err(domain(ErrorCode::Stopped, "Download cancelled"));
        }
        total += file.size;
        if [&verified, &staging].into_iter().any(|dir| {
            dir.join(&file.name).is_file()
                && file_hash(&dir.join(&file.name), file.size, file.lfs, stop)
                    .is_ok_and(|hash| hash == file.digest)
        }) {
            continue;
        }
        let partial = staging.join(format!("{}.part", file.name));
        let offset = partial
            .symlink_metadata()
            .ok()
            .filter(|m| m.is_file() && m.len() < file.size)
            .map_or(0, |m| m.len());
        bytes += file.size - offset;
    }
    Ok(Offer {
        id: plan.id.clone(),
        kind: if plan.runtime { "runtime" } else { "model" }.into(),
        bytes,
        total_bytes: total,
        disk_bytes: if plan.runtime {
            bytes.saturating_add(total.saturating_mul(3))
        } else {
            bytes
        },
    })
}

pub(super) async fn obtain(
    app: &App,
    prefs: &Preferences,
    plan: &Plan,
    offer: &Offer,
    signal: &CancellationToken,
    mut progress: impl FnMut(u64, u64),
) -> ApiResult<PathBuf> {
    use kvalah_governor::{Network, Phase};
    let root = app.profile.join(plan.cache());
    let dirs = app.data.child(plan.cache(), true).map_err(bridge_error)?;
    let target = root.join(&plan.id);
    if target.try_exists().map_err(|_| unavailable())? {
        dirs.child(&plan.id, false).map_err(bridge_error)?;
        if offer.bytes != 0 {
            return Err(domain(
                ErrorCode::HashMismatch,
                "Published model cache is no longer intact",
            ));
        }
        return Ok(target);
    }
    if offer.bytes != 0
        && !prefs
            .setup
            .approval
            .as_ref()
            .is_some_and(|a| a.id == offer.id && a.bytes >= offer.bytes)
    {
        return Err(domain(
            ErrorCode::DownloadApproval,
            "Approve the pending model download size",
        ));
    }
    if super::participation::disk_available(app).unwrap_or_default() < offer.disk_bytes {
        return Err(domain(
            ErrorCode::DiskSpace,
            "Insufficient disk space for the model",
        ));
    }
    let staging = root.join(format!("{}.partial", plan.id));
    dirs.child(&format!("{}.partial", plan.id), true)
        .map_err(bridge_error)?;
    let context = preparation::LocalContext::new(&app.compute, app, prefs)?;
    let started = std::time::Instant::now();
    let _transfer = app
        .data
        .lock_file(".compute-transfer-lock")
        .map_err(bridge_error)?;
    _transfer
        .try_lock()
        .map_err(|_| domain(ErrorCode::Conflict, "Another model transfer is active"))?;
    let mut governor = preparation::local_governor(
        &context.path,
        context.policy.clone(),
        context.sample()?,
        context.paused,
    )?;
    let network = if plan
        .files
        .iter()
        .any(|a| matches!(a.source, AssetSource::Https(_)))
    {
        Some(Network::Wan)
    } else {
        None
    };
    let mut done = offer.total_bytes - offer.bytes;
    let mut bytes_left = prefs.setup.approval.as_ref().map_or(0, |a| a.bytes);
    let mut next_sample = started;
    for asset in &plan.files {
        if signal.is_cancelled() {
            return Err(domain(ErrorCode::Stopped, "Download cancelled"));
        }
        let output = staging.join(&asset.name);
        if output.is_file()
            && file_hash(&output, asset.size, asset.lfs, signal).is_ok_and(|h| h == asset.digest)
        {
            continue;
        }
        let partial = staging.join(format!("{}.part", asset.name));
        let existing = partial.symlink_metadata().ok();
        if existing.as_ref().is_some_and(|meta| !meta.is_file()) {
            return Err(domain(
                ErrorCode::ForbiddenScope,
                "Unsafe staged model path",
            ));
        }
        let mut offset = existing.as_ref().map_or(0, |m| m.len());
        if offset >= asset.size {
            if file_hash(&partial, asset.size, asset.lfs, signal).is_ok_and(|h| h == asset.digest) {
                tokio::fs::rename(&partial, &output)
                    .await
                    .map_err(|_| unavailable())?;
                continue;
            }
            tokio::fs::remove_file(&partial)
                .await
                .map_err(|_| unavailable())?;
            offset = 0;
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&partial)
            .await
            .map_err(|_| unavailable())?;
        if file.metadata().await.map_err(|_| unavailable())?.len() != offset {
            return Err(domain(ErrorCode::Conflict, "Staged model changed"));
        }
        while offset < asset.size {
            if std::time::Instant::now() >= next_sample {
                governor.set_sensors(context.sample()?);
                next_sample = std::time::Instant::now() + std::time::Duration::from_secs(2);
            }
            let time = preparation::moment(started);
            if !governor.decide(time, Phase::Network, true, network).run {
                return Err(domain(ErrorCode::Paused, "Governor paused the transfer"));
            }
            let allowed = (asset.size - offset)
                .min(governor.traffic_remaining(network))
                .min(bytes_left)
                .min(8 << 20);
            if allowed == 0 {
                return Err(domain(
                    ErrorCode::TrafficCap,
                    "Download approval or daily traffic budget exhausted",
                ));
            }
            let bytes = match &asset.source {
                AssetSource::Fixture(path) => {
                    let mut source = tokio::fs::File::open(path)
                        .await
                        .map_err(|_| unavailable())?;
                    source
                        .seek(io::SeekFrom::Start(offset))
                        .await
                        .map_err(|_| unavailable())?;
                    let mut target = vec![0; allowed as usize];
                    source
                        .read_exact(&mut target)
                        .await
                        .map_err(|_| unavailable())?;
                    target
                }
                AssetSource::Https(url) => {
                    let end = offset + allowed - 1;
                    let range = offset != 0 || allowed != asset.size;
                    let mut res =
                        trusted_get(url, range.then(|| format!("bytes={offset}-{end}")), signal)
                            .await?;
                    if (range
                        && (res.status().as_u16() != 206
                            || res
                                .headers()
                                .get("content-range")
                                .and_then(|v| v.to_str().ok())
                                != Some(&format!("bytes {offset}-{end}/{}", asset.size))))
                        || (!range && res.status().as_u16() != 200)
                    {
                        return Err(unavailable());
                    }
                    let mut data = Vec::new();
                    loop {
                        let packet = tokio::select! {_=signal.cancelled()=>return Err(domain(ErrorCode::Stopped,"Download cancelled")),
                        chunk=res.chunk()=>chunk.map_err(|_|unavailable())?};
                        let Some(packet) = packet else { break };
                        governor.account(
                            preparation::moment(started),
                            0,
                            0,
                            0,
                            packet.len() as u64,
                            network,
                        );
                        preparation::save_ledger(&app.profile, &governor)?;
                        if data.len() + packet.len() > allowed as usize {
                            return Err(domain(
                                ErrorCode::TrafficCap,
                                "Server exceeded approved transfer size",
                            ));
                        }
                        data.extend_from_slice(&packet);
                    }
                    data
                }
            };
            if signal.is_cancelled() {
                return Err(domain(ErrorCode::Stopped, "Download cancelled"));
            }
            if bytes.len() as u64 != allowed {
                return Err(unavailable());
            }
            file.write_all(&bytes).await.map_err(|_| unavailable())?;
            file.sync_data().await.map_err(|_| unavailable())?;
            if network.is_none() {
                governor.account(preparation::moment(started), 0, 0, 0, allowed, network);
                preparation::save_ledger(&app.profile, &governor)?;
            }
            bytes_left -= allowed;
            offset += allowed;
            done += allowed;
            progress(done, offer.total_bytes);
        }
        drop(file);
        if file_hash(&partial, asset.size, asset.lfs, signal)? != asset.digest {
            return Err(domain(
                ErrorCode::HashMismatch,
                "Downloaded model file differs from the pinned inventory",
            ));
        }
        tokio::fs::rename(&partial, &output)
            .await
            .map_err(|_| unavailable())?;
    }
    tokio::fs::rename(&staging, &target)
        .await
        .map_err(|_| unavailable())?;
    Ok(target)
}

#[cfg(test)]
mod asset_digest_tests {
    use super::*;
    #[test]
    fn streamed_lfs_and_git_sha_are_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("fixture.txt");
        let stop = CancellationToken::new();
        for n in [3, 131071, 131072, 131073, 261000] {
            let buf = vec![b'a'; n];
            std::fs::write(&path, &buf).unwrap();
            let sha = Sha256Digest::from_bytes(Sha256::digest(&buf).into()).to_string();
            let mut blob = format!("blob {n}\0").into_bytes();
            blob.extend_from_slice(&buf);
            let oid = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &blob)
                .as_ref()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            let result = file_hashes(&path, n as u64, true, &stop).unwrap();
            assert_eq!(result, (sha.clone(), Some(oid)));
            assert_eq!(
                file_hashes(&path, n as u64, false, &stop).unwrap(),
                (sha, None)
            );
            assert!(file_hashes(&path, n as u64 + 1, false, &stop).is_err());
        }
        stop.cancel();
        assert!(file_hashes(&path, 261000, true, &stop).is_err());
    }
}
