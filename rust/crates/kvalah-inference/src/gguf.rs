//! Read-only inventory of the configured Ollama manifests and model layers.
use serde::Serialize;
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

const REGISTRY: &str = "registry.ollama.ai";
const MANIFEST_LIMIT: u64 = 1_000_000;
const MAX_ENTRIES: usize = 20_000;
const MAX_MODELS: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct LocalModel {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub source: &'static str,
}

pub fn configured_ollama_models() -> Option<PathBuf> {
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)?;
    if let Ok(value) = std::env::var("OLLAMA_MODELS") {
        let value = value.trim().trim_matches('"');
        if !value.is_empty() {
            if value == "~" {
                return Some(home);
            }
            if let Some(rest) = value
                .strip_prefix("~/")
                .or_else(|| value.strip_prefix("~\\"))
            {
                return Some(home.join(rest));
            }
            let value = if cfg!(windows) && value.to_ascii_lowercase().starts_with("%userprofile%")
            {
                home.join(value["%userprofile%".len()..].trim_start_matches(['/', '\\']))
            } else {
                PathBuf::from(value)
            };
            return value.is_absolute().then_some(value);
        }
    }
    Some(home.join(".ollama").join("models"))
}

fn part(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 255
        && !matches!(text, "." | "..")
        && !text.contains(['/', '\\', ':', '\0'])
        && !text.chars().any(char::is_control)
}

fn split_name(name: &str) -> Option<(Vec<&str>, &str)> {
    let name = name.trim();
    let (model, tag) =
        if let Some((model, tag)) = name.rsplit_once(':').filter(|(_, tag)| !tag.contains('/')) {
            let tag = tag.split('@').next()?;
            (model, if tag.is_empty() { "latest" } else { tag })
        } else {
            (name, "latest")
        };
    let mut parts: Vec<_> = model.split('/').collect();
    match parts.len() {
        1 => parts.splice(0..0, [REGISTRY, "library"]).count(),
        2 => parts.splice(0..0, [REGISTRY]).count(),
        _ => 0,
    };
    if parts.len() > 16 || !parts.iter().copied().chain([tag]).all(part) {
        return None;
    }
    Some((parts, tag))
}

fn layer(value: &Value) -> Option<String> {
    let weights = value["layers"]
        .as_array()?
        .iter()
        .find(|l| l["mediaType"] == "application/vnd.ollama.image.model")?;
    let digest = weights["digest"].as_str()?;
    let hash = digest
        .strip_prefix("sha256:")
        .or_else(|| digest.strip_prefix("sha256-"))?;
    (hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')))
    .then(|| format!("sha256-{hash}"))
}

fn regular_in(root: &Path, file: &Path) -> io::Result<PathBuf> {
    let canonical = file.canonicalize()?;
    if !canonical.starts_with(root) || !canonical.metadata()?.is_file() {
        return Err(io::Error::other(
            "model path is outside the configured store",
        ));
    }
    Ok(canonical)
}

fn resolve_manifest(root: &Path, file: &Path, name: &str) -> io::Result<LocalModel> {
    let manifest = regular_in(root, file)?;
    let mut body = Vec::new();
    File::open(manifest)?
        .take(MANIFEST_LIMIT + 1)
        .read_to_end(&mut body)?;
    if body.len() as u64 > MANIFEST_LIMIT {
        return Err(io::Error::other("model manifest exceeds size limit"));
    }
    let manifest: Value = serde_json::from_slice(&body)?;
    let file =
        layer(&manifest).ok_or_else(|| io::Error::other("model has no recognized weight file"))?;
    let blob = regular_in(root, &root.join("blobs").join(file))?;
    let size = inspect_file(&blob)?;
    Ok(LocalModel {
        name: name.into(),
        path: blob,
        size,
        source: "manifest",
    })
}

pub fn inspect_file(path: &Path) -> io::Result<u64> {
    inspect_open_file(&mut File::open(path)?)
}

pub fn inspect_open_file(file: &mut File) -> io::Result<u64> {
    let meta = file.metadata()?;
    let mut header = [0; 24];
    if !meta.is_file() {
        return Err(io::Error::other("GGUF requires a regular file"));
    }
    file.read_exact(&mut header)?;
    let version = u32::from_le_bytes(header[4..8].try_into().expect("header width"));
    let tensors = u64::from_le_bytes(header[8..16].try_into().expect("header width"));
    if &header[..4] != b"GGUF" || !(2..=3).contains(&version) || tensors == 0 {
        return Err(io::Error::other("unsupported GGUF header"));
    }
    Ok(meta.len())
}

pub fn resolve_ollama_model(root: &Path, name: &str) -> io::Result<LocalModel> {
    let (parts, tag) =
        split_name(name).ok_or_else(|| io::Error::other("invalid Ollama model name"))?;
    let root = root.canonicalize()?;
    let path = parts
        .iter()
        .fold(root.join("manifests"), |path, part| path.join(part))
        .join(tag);
    resolve_manifest(&root, &path, name)
}

pub fn scan_manifests(root: &Path) -> io::Result<Vec<LocalModel>> {
    let root = root.canonicalize()?;
    let mut stack = vec![(root.join("manifests"), Vec::<String>::new())];
    let mut models = Vec::new();
    let mut seen = 0_usize;
    while let Some((dir, prefix)) = stack.pop() {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for item in entries {
            seen += 1;
            if seen > MAX_ENTRIES || models.len() >= MAX_MODELS {
                return Err(io::Error::other(
                    "configured model inventory exceeds scan limits",
                ));
            }
            let item = item?;
            let ty = item.file_type()?;
            let name = item.file_name().to_string_lossy().into_owned();
            if !part(&name) {
                continue;
            }
            let mut parts = prefix.clone();
            parts.push(name);
            if ty.is_dir() && parts.len() < 16 {
                stack.push((item.path(), parts));
            } else if ty.is_file() && parts.len() >= 4 {
                let (base, tag) = parts.split_at(parts.len() - 1);
                let (registry, description) = base.split_first().expect("minimum length checked");
                let segments = if registry == REGISTRY && description[0] == "library" {
                    &description[1..]
                } else if registry == REGISTRY {
                    description
                } else {
                    base
                };
                let canonical_name = format!("{}:{}", segments.join("/"), tag[0]);
                if let Ok(model) = resolve_manifest(&root, &item.path(), &canonical_name) {
                    models.push(model);
                }
            }
        }
    }
    models.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.name.cmp(&b.name))
    });
    Ok(models)
}
