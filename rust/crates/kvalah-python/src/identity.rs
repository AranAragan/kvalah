use crate::Error;
use kvalah_protocol::{
    canonical::Limits,
    hash::{hash_json, sha256_file},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

fn normal(value: &str) -> Option<String> {
    let p = Path::new(value);
    if !p.is_absolute() {
        return None;
    }
    let mut path = PathBuf::new();
    for component in p.components() {
        match component {
            Component::ParentDir => {
                path.pop();
            }
            Component::CurDir => {}
            other => path.push(other.as_os_str()),
        }
    }
    let mut text = path.to_str()?.to_owned();
    if cfg!(windows) {
        text = text.to_lowercase();
    }
    if (value.ends_with(std::path::MAIN_SEPARATOR) || cfg!(windows) && value.ends_with('/'))
        && !text.ends_with(std::path::MAIN_SEPARATOR)
    {
        text.push(std::path::MAIN_SEPARATOR);
    }
    Some(text)
}
pub fn hash_package(root: &Path) -> io::Result<String> {
    // Python pathlib sorted(Path) compares path components, not whole relative strings.
    fn walk(root: &Path, dir: &Path, entries: &mut Vec<PathBuf>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                walk(root, &path, entries)?;
            } else if path.extension().is_some_and(|x| x == "py") {
                if kind.is_symlink() || !kind.is_file() {
                    return Err(io::Error::other("invalid package entry"));
                }
                entries.push(
                    path.strip_prefix(root)
                        .map_err(io::Error::other)?
                        .to_owned(),
                );
            }
        }
        Ok(())
    }
    let mut entries = Vec::new();
    walk(root, root, &mut entries)?;
    entries.sort();
    let mut digest = Sha256::new();
    for path in entries {
        let name = path
            .to_str()
            .ok_or(io::ErrorKind::InvalidData)?
            .replace(std::path::MAIN_SEPARATOR, "/");
        digest.update(name.as_bytes());
        digest.update([0]);
        digest.update(sha256_file(root.join(path))?.as_bytes());
    }
    Ok(kvalah_core::Sha256Digest::from_bytes(digest.finalize().into()).to_string())
}

/// Compute the Node checkedRuntimeProbe wire object using observed values.
/// The caller must compare package_sha256 to hash_package at the trusted source.
pub fn checked_probe(
    probe: &Value,
    python: &str,
    backend: &str,
    app_version: &str,
) -> Option<Value> {
    let normalized = normal(python)?;
    let package = probe["package_sha256"].as_str()?;
    if probe["backend_ok"] != true
        || probe["fusion_protocol"] != 1
        || !matches!(backend, "mlx" | "cuda" | "mock" | "torch-cpu-test")
        || normal(probe["executable"].as_str()?)? != normalized
        || package.len() != 64
        || !package
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let prefix = normal(probe["prefix"].as_str()?)?;
    let fields = json!({"python":normalized,"prefix":prefix,"package":package,"transformers":probe["transformers"],"mlx_lm":probe["mlx_lm"],"mlx_vlm":probe["mlx_vlm"],"precision":probe["precision"]});
    let fingerprint = hash_json(&serde_json::to_vec(&fields).ok()?, Limits::default()).ok()?;
    let mut rt = json!({});
    for (k, v) in [
        ("os", &probe["platform"]),
        ("os_version", &probe["os_version"]),
        ("python", &probe["python"]),
        ("mlx", &probe["mlx"]),
        ("torch", &probe["torch"]),
        ("sidecar", &probe["sidecar"]),
        ("kvalah", &json!(app_version)),
    ] {
        let s = v.as_str().filter(|s| {
            !s.is_empty()
                && s.encode_utf16().count() <= 100
                && !s.chars().any(|c| c < ' ')
                && !(k == "mlx" && *s == "?")
        });
        rt[k] = json!(s);
    }
    if rt["sidecar"] != "0.4.0"
        || ["os", "python", "kvalah"].iter().any(|k| rt[*k].is_null())
        || backend == "mlx" && rt["mlx"].is_null()
        || backend == "cuda" && rt["torch"].is_null()
    {
        return None;
    }
    Some(json!({"protocol":1,"backend":backend,"runtime":rt,"fingerprint":fingerprint.to_string()}))
}

/// The caller owns both the allowed maximum age and the time domain.
pub fn confirm(
    expected: &Value,
    actual: &Value,
    checked_ms: u64,
    now_ms: u64,
    max_age_ms: u64,
) -> Result<(), Error> {
    if checked_ms == 0
        || now_ms
            .checked_sub(checked_ms)
            .is_none_or(|age| age > max_age_ms)
    {
        return Err(Error::new("RUNTIME_STALE"));
    }
    let rt = &actual["runtime"];
    if expected != actual
        || actual["protocol"] != 1
        || actual["fingerprint"]
            .as_str()
            .is_none_or(|s| s.parse::<kvalah_core::Sha256Digest>().is_err())
        || rt["sidecar"] != "0.4.0"
        || ["os", "python", "kvalah"]
            .into_iter()
            .any(|k| rt[k].as_str().is_none_or(|s| s.is_empty()))
        || !matches!(
            actual["backend"].as_str(),
            Some("mock" | "mlx" | "cuda" | "torch-cpu-test")
        )
        || actual["backend"] == "mlx" && rt["mlx"].as_str().is_none_or(str::is_empty)
        || actual["backend"] == "cuda" && rt["torch"].as_str().is_none_or(str::is_empty)
    {
        return Err(Error::new("RUNTIME_MISMATCH"));
    }
    Ok(())
}
