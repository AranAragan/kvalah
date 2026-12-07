use crate::{Result, err, io_error};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use kvalah_core::{ErrorCode, Sha256Digest};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

pub(crate) fn root(path: &Path) -> Result<Dir> {
    let name = path
        .file_name()
        .ok_or_else(|| err(ErrorCode::InvalidSchema, "missing directory name"))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = Dir::open_ambient_dir(parent, cap_std::ambient_authority()).map_err(io_error)?;
    subdir(&parent, Path::new(name))
}

pub(crate) fn subdir(dir: &Dir, name: &Path) -> Result<Dir> {
    let sub = dir.open_dir_nofollow(name).map_err(io_error)?;
    #[cfg(windows)]
    reject_reparse(&sub.try_clone().map_err(io_error)?.into_std_file())?;
    Ok(sub)
}

pub(crate) fn ensure_dir(dir: &Dir, name: &str) -> Result<Dir> {
    match dir.create_dir(name) {
        Ok(()) => sync_directory(dir)?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(io_error(e)),
    }
    subdir(dir, Path::new(name))
}

#[cfg(windows)]
fn reject_reparse(file: &File) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    if file.metadata().map_err(io_error)?.file_attributes() & 0x400 != 0 {
        return Err(err(
            ErrorCode::HashMismatch,
            "reparse points are outside the storage contract",
        ));
    }
    Ok(())
}

pub(crate) fn regular(dir: &Dir, name: &str) -> Result<File> {
    open_regular(dir, name, false)
}

pub(crate) fn open_regular(dir: &Dir, name: &str, write: bool) -> Result<File> {
    let metadata = dir.symlink_metadata(name).map_err(io_error)?;
    if !metadata.is_file() || metadata.is_symlink() {
        return Err(err(
            ErrorCode::HashMismatch,
            "storage member is not a regular file",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(write).follow(FollowSymlinks::No);
    let file = dir.open_with(name, &options).map_err(io_error)?.into_std();
    #[cfg(windows)]
    reject_reparse(&file)?;
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(err(ErrorCode::HashMismatch, "storage member changed type"));
    }
    Ok(file)
}

pub(crate) fn create_file(dir: &Dir, name: &str) -> Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    dir.open_with(name, &options)
        .map(|f| f.into_std())
        .map_err(io_error)
}

pub(crate) fn sync_directory(dir: &Dir) -> Result<()> {
    #[cfg(unix)]
    dir.open(".")
        .map_err(io_error)?
        .sync_all()
        .map_err(io_error)?;
    // Windows does not expose fsync for ordinary directory handles. Callers
    // flush the file before publication, then use the filesystem's atomic link
    // or rename. This contract is tested for process failure, not power loss.
    #[cfg(windows)]
    let _ = dir;
    Ok(())
}

pub(crate) fn read_bounded(dir: &Dir, name: &str, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    regular(dir, name)?
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > max {
        return Err(err(
            ErrorCode::TooLarge,
            "storage metadata exceeds its limit",
        ));
    }
    Ok(bytes)
}

pub(crate) fn random_name(prefix: &str) -> Result<String> {
    let mut random = [0; 16];
    getrandom::fill(&mut random)
        .map_err(|_| err(ErrorCode::Unavailable, "system randomness unavailable"))?;
    let tail: String = random.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{prefix}-{tail}"))
}

pub(crate) fn replace(dir: &Dir, name: &str, bytes: &[u8]) -> Result<()> {
    replace_retrying(dir, name, bytes, || Ok(()))
}

pub(crate) fn replace_retrying(
    dir: &Dir,
    name: &str,
    bytes: &[u8],
    mut before_retry: impl FnMut() -> Result<()>,
) -> Result<()> {
    let mut trace =
        (std::env::var("KVALAH_B09_PROFILE").as_deref() == Ok("1")).then(std::time::Instant::now);
    let mut phases = [0; 4];
    let mut mark = |index: usize| {
        if let Some(previous) = trace.as_mut() {
            let now = std::time::Instant::now();
            phases[index] = now.duration_since(*previous).as_micros();
            *previous = now;
        }
    };
    let temporary = random_name("writing")?;
    let result = (|| {
        let mut file = create_file(dir, &temporary)?;
        file.write_all(bytes).map_err(io_error)?;
        mark(0);
        // The ordered APFS flush is followed by a full sync of the directory
        // on successful publication. Acknowledgement stays after that barrier.
        kvalah_platform::sync_before_atomic_replace(&file).map_err(io_error)?;
        mark(1);
        drop(file);
        // Windows can report access denied while another reader has the target
        // open without sharing delete access. Keep the staged bytes and retry
        // the same confined atomic rename, with a bounded delay.
        if cfg!(windows) {
            for delay in [4, 8, 16, 32, 64] {
                match dir.rename(&temporary, dir, name) {
                    Ok(()) => {
                        mark(2);
                        let synced = sync_directory(dir);
                        mark(3);
                        return synced;
                    }
                    Err(error) if matches!(error.raw_os_error(), Some(5 | 32 | 33)) => {
                        if std::env::var("KVALAH_B09_PROFILE").as_deref() == Ok("1") {
                            eprintln!(
                                "{}",
                                serde_json::json!({"event":"b09_rename_retry","error":error.raw_os_error(),"delay_ms":delay})
                            );
                        }
                    }
                    Err(error) => return Err(io_error(error)),
                }
                std::thread::sleep(std::time::Duration::from_millis(delay));
                before_retry()?;
            }
        }
        dir.rename(&temporary, dir, name).map_err(io_error)?;
        mark(2);
        let synced = sync_directory(dir);
        mark(3);
        synced
    })();
    if trace.is_some() {
        let kind = match name {
            "resource-ownership.json" => "resource_fence",
            "PLAN.md" | "STATUS.md" => "workflow",
            _ if name.ends_with(".json") => "json",
            _ => "other",
        };
        eprintln!(
            "{}",
            serde_json::json!({"event":"b09_storage","kind":kind,"ok":result.is_ok(),
            "create_write_us":phases[0],"file_sync_us":phases[1],"rename_us":phases[2],"directory_sync_us":phases[3]})
        );
    }
    if result.is_err() {
        let _ = dir.remove_file(&temporary);
    }
    result
}

pub(crate) fn stream(
    reader: &mut impl Read,
    writer: &mut impl Write,
    max: u64,
) -> Result<(Sha256Digest, u64)> {
    stream_profiled(reader, writer, max, None)
}

pub(crate) fn stream_profiled(
    reader: &mut impl Read,
    writer: &mut impl Write,
    max: u64,
    mut timings: Option<&mut crate::stream_store::StreamTimings>,
) -> Result<(Sha256Digest, u64)> {
    use crate::stream_store::timed;
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let n = match timed(timings.as_deref_mut().map(|p| &mut p.read_ms), || {
            reader.read(&mut buffer)
        }) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_error(e)),
        };
        bytes = bytes
            .checked_add(n as u64)
            .filter(|n| *n <= max)
            .ok_or_else(|| err(ErrorCode::TooLarge, "file exceeds declared bound"))?;
        timed(timings.as_deref_mut().map(|p| &mut p.hash_ms), || {
            hash.update(&buffer[..n])
        });
        writer.write_all(&buffer[..n]).map_err(io_error)?;
    }
    Ok((Sha256Digest::from_bytes(hash.finalize().into()), bytes))
}
