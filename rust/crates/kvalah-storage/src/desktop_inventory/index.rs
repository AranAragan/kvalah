use crate::ReadOnly;
use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::Dir;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::time::{Duration, Instant};

const MAX_CHECKPOINTS: usize = 16_000;
const MAX_DATASETS: usize = 2_000;
const MAX_INDEX_HASHES: usize = 128_000;

pub(super) struct Index {
    pub(super) hashes: HashMap<String, &'static str>,
    pub(super) complete: bool,
}

fn local_member(root: &Dir, parent: &Path, file: &str, device: u64) -> io::Result<bool> {
    let mut dir = root.try_clone()?;
    for component in parent.iter() {
        let metadata = match dir.symlink_metadata(component) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        if super::link_or_reparse(&metadata) || metadata.dev() != device || !metadata.is_dir() {
            return Err(io::Error::other("invalid inventory index directory"));
        }
        dir = dir.open_dir_nofollow(component)?;
        let actual = dir.dir_metadata()?;
        if super::link_or_reparse(&actual) || actual.dev() != device {
            return Err(io::Error::other("inventory index crossed a volume"));
        }
    }
    match dir.symlink_metadata(file) {
        Ok(metadata)
            if metadata.is_file()
                && !super::link_or_reparse(&metadata)
                && metadata.dev() == device =>
        {
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        _ => Err(io::Error::other("invalid inventory database")),
    }
}

fn add(index: &mut Index, hash: &str, category: &'static str) {
    if hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        if index.hashes.len() == MAX_INDEX_HASHES && !index.hashes.contains_key(hash) {
            index.complete = false;
        } else {
            index.hashes.insert(hash.to_owned(), category);
        }
    }
}

fn read_index(
    file: &Path,
    index: &mut Index,
    is_coordinator: bool,
    deadline: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut db = ReadOnly::open(file)?;
    let connection = db.connection_mut();
    connection.busy_timeout(Duration::ZERO)?;
    connection.progress_handler(1_000, Some(move || Instant::now() >= deadline))?;
    connection.execute_batch("BEGIN DEFERRED;")?;
    let mut checkpoints = connection.prepare(
        "SELECT DISTINCT CASE WHEN length(hash)=64 THEN hash ELSE NULL END FROM checkpoints LIMIT 16001",
    )?;
    let mut rows = checkpoints.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        count += 1;
        if count > MAX_CHECKPOINTS || Instant::now() >= deadline {
            index.complete = false;
            break;
        }
        if let Ok(Some(hash)) = row.get::<_, Option<String>>(0) {
            add(
                index,
                &hash,
                if is_coordinator {
                    "adapters"
                } else {
                    "checkpoints"
                },
            );
        }
    }
    if !is_coordinator || Instant::now() >= deadline {
        return Ok(());
    }
    let mut datasets = connection.prepare(
        "SELECT CASE WHEN length(manifest_hash)=64 THEN manifest_hash ELSE NULL END,
             CASE WHEN length(CAST(manifest AS BLOB))<=4194304 THEN manifest ELSE NULL END
         FROM datasets LIMIT 2001",
    )?;
    let mut rows = datasets.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        count += 1;
        if count > MAX_DATASETS || Instant::now() >= deadline {
            index.complete = false;
            break;
        }
        if let Ok(Some(hash)) = row.get::<_, Option<String>>(0) {
            add(index, &hash, "datasets");
        }
        let Some(manifest) = row.get::<_, Option<String>>(1)? else {
            index.complete = false;
            continue;
        };
        let manifest: Value = serde_json::from_str(&manifest)?;
        let Some(shards) = manifest.get("shards").filter(|value| !value.is_null()) else {
            continue;
        };
        for split in shards
            .as_object()
            .ok_or_else(|| io::Error::other("invalid dataset shards"))?
            .values()
        {
            let shards = split
                .as_array()
                .ok_or_else(|| io::Error::other("invalid dataset split"))?;
            for shard in shards {
                if Instant::now() >= deadline {
                    index.complete = false;
                    return Ok(());
                }
                if let Some(hash) = shard.get("sha256").and_then(Value::as_str) {
                    add(index, hash, "datasets");
                }
            }
        }
    }
    Ok(())
}

pub(super) fn read(root: &Dir, resolved: &Path, device: u64, deadline: Instant) -> Index {
    let mut index = Index {
        hashes: HashMap::new(),
        complete: true,
    };
    // This order preserves the original precedence for digests present in both stores.
    for (parent, name, is_coordinator) in [
        ("compute-v2/coordinator/db", "coordinator.sqlite", true),
        ("compute-v2/fusion", "fusion.sqlite", false),
    ] {
        if Instant::now() >= deadline {
            index.complete = false;
            break;
        }
        let parent = Path::new(parent);
        match local_member(root, parent, name, device) {
            Ok(true) => {
                let path = resolved.join(parent).join(name);
                if !path.canonicalize().is_ok_and(|target| target == path)
                    || read_index(&path, &mut index, is_coordinator, deadline).is_err()
                {
                    index.complete = false;
                }
            }
            Ok(false) => {}
            Err(_) => index.complete = false,
        }
    }
    index
}
