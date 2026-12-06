//! Read-only storage inventory for the managed desktop data directory.
mod index;
mod summary;
#[cfg(test)]
mod tests;

pub use summary::{Entry, summarize};

use cap_fs_ext::{DirExt, MetadataExt as DeviceMetadata};
use cap_std::fs::{Dir, Metadata, ReadDir};
use kvalah_platform::volume_space;
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use summary::exact;

const ENTRY_LIMIT: usize = 18_000;
const DEPTH_LIMIT: usize = 128;
const SCAN_DURATION: Duration = Duration::from_millis(3500);
const CACHE_DURATION: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
pub struct ScanLimits {
    pub max_entries: usize,
    pub max_time: Duration,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            max_entries: ENTRY_LIMIT,
            max_time: SCAN_DURATION,
        }
    }
}

pub struct Inventory {
    root: PathBuf,
    cache: Mutex<Option<(Instant, Value)>>,
}

impl Inventory {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            cache: Mutex::new(None),
        }
    }

    /// Call from a blocking executor. Concurrent readers share one walk.
    pub fn get(&self) -> io::Result<Value> {
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| io::Error::other("storage inventory cache unavailable"))?;
        if let Some((measured, result)) = cache.as_ref()
            && measured.elapsed() < CACHE_DURATION
        {
            return Ok(result.clone());
        }
        let result = scan(&self.root, ScanLimits::default())?;
        *cache = Some((Instant::now(), result.clone()));
        Ok(result)
    }
}

struct WalkDirectory {
    directory: Dir,
    entries: ReadDir,
    relative: PathBuf,
}

impl WalkDirectory {
    fn open(directory: Dir, relative: PathBuf) -> io::Result<Self> {
        let entries = directory.entries()?;
        Ok(Self {
            directory,
            entries,
            relative,
        })
    }
}

fn link_or_reparse(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 || metadata.is_symlink()
    }
    #[cfg(unix)]
    {
        metadata.is_symlink()
    }
}

#[cfg(unix)]
fn allocation(metadata: &Metadata) -> Option<u64> {
    use cap_std::fs::MetadataExt;
    metadata.blocks().checked_mul(512)
}

#[cfg(windows)]
fn allocation(parent: &Dir, name: &OsStr, metadata: &Metadata) -> Option<u64> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
    use cap_std::fs::{OpenOptions, OpenOptionsExt};
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let mut options = OpenOptions::new();
    options
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .follow(FollowSymlinks::No);
    let file = parent.open_with(name, &options).ok()?;
    let actual = file.metadata().ok()?;
    if link_or_reparse(&actual)
        || !actual.is_file()
        || actual.dev() != metadata.dev()
        || actual.ino() != metadata.ino()
    {
        return None;
    }
    kvalah_platform::file_allocation(&file.into_std()).ok()
}

fn measure_file(parent: &Dir, name: &OsStr, metadata: &Metadata) -> Option<u64> {
    if metadata.ino() == 0 && metadata.nlink() > 1 {
        return None;
    }
    #[cfg(unix)]
    {
        let _ = (parent, name);
        allocation(metadata)
    }
    #[cfg(windows)]
    allocation(parent, name, metadata)
}

fn measure_volume(root: &Dir) -> Option<Value> {
    let handle = root.try_clone().ok()?.into_std_file();
    let volume = volume_space(&handle).ok()?;
    let (total, free, available) = (
        exact(volume.total)?,
        exact(volume.free)?,
        exact(volume.available)?,
    );
    (total > 0 && available <= free && free <= total).then(|| {
        json!({
            "total_bytes": total, "free_bytes": free, "available_bytes": available,
            "used_bytes": total - free,
        })
    })
}

pub fn scan(data_dir: &Path, limits: ScanLimits) -> io::Result<Value> {
    let max_entries = limits.max_entries.min(ENTRY_LIMIT);
    let deadline = Instant::now() + limits.max_time.min(SCAN_DURATION);
    let resolved = data_dir.canonicalize()?;
    let root = crate::files::root(&resolved).map_err(io::Error::other)?;
    let device = root.dir_metadata()?.dev();
    let volume = measure_volume(&root);
    let index = index::read(&root, &resolved, device, deadline);
    let mut pending = vec![WalkDirectory::open(root, PathBuf::new())?];
    let mut entries = Vec::new();
    let (mut visited, mut skipped) = (0, 0);
    let mut complete = true;

    while let Some(top) = pending.last_mut() {
        let Some(entry) = top.entries.next() else {
            pending.pop();
            continue;
        };
        visited += 1;
        if visited > max_entries || Instant::now() >= deadline {
            complete = false;
            break;
        }
        let name = match entry {
            Ok(entry) => entry.file_name(),
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let Ok(metadata) = top.directory.symlink_metadata(&name) else {
            complete = false;
            continue;
        };
        if link_or_reparse(&metadata) || metadata.dev() != device {
            skipped += 1;
            continue;
        }
        let relative = top.relative.join(&name);
        if metadata.is_dir() {
            // Keep only the current DFS chain of handles, with a fixed depth limit.
            let opened = top
                .directory
                .open_dir_nofollow(&name)
                .and_then(|directory| {
                    let actual = directory.dir_metadata()?;
                    if actual.dev() != device || link_or_reparse(&actual) {
                        return Ok(None);
                    }
                    WalkDirectory::open(directory, relative).map(Some)
                });
            match opened {
                Ok(Some(next)) if pending.len() < DEPTH_LIMIT => pending.push(next),
                Ok(None) => skipped += 1,
                _ => complete = false,
            }
        } else if metadata.is_file() {
            let allocated = measure_file(&top.directory, &name, &metadata);
            let link =
                (metadata.nlink() != 1 && allocated.is_some()).then(|| (device, metadata.ino()));
            let indexed = name
                .to_str()
                .and_then(|name| index.hashes.get(name).copied());
            entries.push(Entry::measured(
                &relative,
                indexed,
                metadata.len(),
                allocated,
                link,
            ));
        }
    }
    let used = volume.as_ref().and_then(|v| v["used_bytes"].as_u64());
    let mut result = summarize(entries, complete, index.complete, used)?;
    let time: u128 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis();
    let row = result
        .as_object_mut()
        .ok_or_else(|| io::Error::other("storage inventory output unavailable"))?;
    row.insert("schema".into(), json!(1));
    row.insert("scope".into(), json!("managed_app_data_on_local_volume"));
    row.insert("source".into(), json!("filesystem"));
    row.insert("measured_at".into(), json!(exact(time)));
    row.insert("complete".into(), json!(complete));
    row.insert("skipped_links_or_mounts".into(), json!(skipped));
    row.insert("classifications_complete".into(), json!(index.complete));
    row.insert("volume".into(), json!(volume));
    Ok(result)
}
