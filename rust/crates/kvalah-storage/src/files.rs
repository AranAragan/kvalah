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
    let b09 = std::env::var("KVALAH_B09_PROFILE").as_deref() == Ok("1");
    let diagnostics = b09 || std::env::var("KVALAH_STORAGE_DIAGNOSTICS").as_deref() == Ok("1");
    let started = std::time::Instant::now();
    let mut trace = b09.then_some(started);
    let mut phases = [0; 4];
    let mut mark = |index: usize| {
        if let Some(previous) = trace.as_mut() {
            let now = std::time::Instant::now();
            phases[index] = now.duration_since(*previous).as_micros();
            *previous = now;
        }
    };
    let temporary = random_name("writing")?;
    let mut phase = "stage";
    let mut attempts = 0;
    let mut last_rename_code = None;
    let mut rename_class = None;
    let result = (|| {
        let mut file = create_file(dir, &temporary)?;
        file.write_all(bytes).map_err(io_error)?;
        mark(0);
        // The ordered APFS flush is followed by a full sync of the directory
        // on successful publication. Acknowledgement stays after that barrier.
        phase = "file_sync";
        kvalah_platform::sync_before_atomic_replace(&file).map_err(io_error)?;
        mark(1);
        drop(file);
        // Windows can report access denied while another reader has the target
        // open without sharing delete access. Keep the staged bytes and retry
        // the same confined atomic rename, with a bounded delay.
        phase = "rename";
        if cfg!(windows) {
            for delay in [4, 8, 16, 32, 64] {
                attempts += 1;
                match dir.rename(&temporary, dir, name) {
                    Ok(()) => {
                        mark(2);
                        phase = "directory_sync";
                        let synced = sync_directory(dir);
                        mark(3);
                        return synced;
                    }
                    Err(error) if matches!(error.raw_os_error(), Some(5 | 32 | 33)) => {
                        last_rename_code = error.raw_os_error();
                        let class = replacement_conflict(dir, name, &error);
                        rename_class = Some(class);
                        #[cfg(windows)]
                        if diagnostics {
                            diagnose_rename(
                                dir,
                                &temporary,
                                name,
                                &error,
                                attempts,
                                started.elapsed(),
                            );
                        }
                        if matches!(class, "invalid_target" | "read_only_target") {
                            return Err(io_error(error));
                        }
                        #[cfg(windows)]
                        if error.raw_os_error() == Some(5) {
                            let replacement =
                                match shared_reader_stage(dir, &temporary, name, bytes) {
                                    Ok((_target, staged)) => {
                                        before_retry()?;
                                        kvalah_platform::replace_with_shared_readers(&staged, name)
                                    }
                                    Err(error) => Err(error),
                                };
                            match replacement {
                                Ok(()) => {
                                    rename_class = Some("shared_readers_preserved");
                                    mark(2);
                                    phase = "directory_sync";
                                    let synced = sync_directory(dir);
                                    mark(3);
                                    return synced;
                                }
                                Err(failure) if diagnostics => {
                                    report_shared_reader_failure(
                                        dir,
                                        name,
                                        &failure,
                                        attempts,
                                        started.elapsed(),
                                    );
                                }
                                Err(_) => {}
                            }
                        }
                        if b09 {
                            eprintln!(
                                "{}",
                                serde_json::json!({"event":"b09_rename_retry","error":error.raw_os_error(),"delay_ms":delay})
                            );
                        }
                    }
                    Err(error) => {
                        last_rename_code = error.raw_os_error();
                        return Err(io_error(error));
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(delay));
                before_retry()?;
            }
        }
        attempts += 1;
        dir.rename(&temporary, dir, name).map_err(|error| {
            last_rename_code = error.raw_os_error();
            rename_class = Some(replacement_conflict(dir, name, &error));
            #[cfg(windows)]
            if diagnostics {
                diagnose_rename(dir, &temporary, name, &error, attempts, started.elapsed());
            }
            io_error(error)
        })?;
        mark(2);
        phase = "directory_sync";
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
    if (diagnostics || result.is_err()) && (result.is_err() || last_rename_code.is_some()) {
        let name_hash = Sha256Digest::from_bytes(Sha256::digest(name).into()).to_string();
        eprintln!(
            "{}",
            serde_json::json!({
                "event":"storage_publication", "operation":"atomic_replace",
                "record":&name_hash[..16], "phase":phase, "attempts":attempts,
                "elapsed_us":started.elapsed().as_micros(),
                "last_rename_os_code":last_rename_code, "rename_class":rename_class,
                "outcome":if result.is_ok() {"committed"} else {"failed"}
            })
        );
    }
    result
}

#[cfg(windows)]
fn shared_reader_stage(
    dir: &Dir,
    staged: &str,
    name: &str,
    bytes: &[u8],
) -> io::Result<(File, File)> {
    use cap_std::fs::OpenOptionsExt;
    use std::os::windows::fs::MetadataExt;
    const DELETE: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const GENERIC_READ: u32 = 0x8000_0000;
    const SHARE_READ_DELETE: u32 = 0x1 | 0x4;
    const SHARE_WRITE: u32 = 0x2;

    let open = |entry, access, share| {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .access_mode(access)
            .share_mode(share)
            .follow(FollowSymlinks::No);
        let file = dir.open_with(entry, &options)?.into_std();
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.file_attributes() & 0x400 != 0
            || metadata.permissions().readonly()
        {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        Ok(file)
    };
    // A compatible reader shares DELETE. Keep this guard through publication
    // so a reader that denies DELETE cannot open between the check and rename.
    let existing = open(
        name,
        DELETE | FILE_READ_ATTRIBUTES,
        SHARE_READ_DELETE | SHARE_WRITE,
    )?;
    // Prove the confined stage still contains the bytes flushed earlier. The
    // share mask denies simultaneous writes to this handle during publication.
    let mut source = open(staged, DELETE | GENERIC_READ, SHARE_READ_DELETE)?;
    let mut buffer = [0; 64 * 1024];
    for expected in bytes.chunks(buffer.len()) {
        let part = &mut buffer[..expected.len()];
        source.read_exact(part)?;
        if part != expected {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    if source.read(&mut buffer[..1])? != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((existing, source))
}

#[cfg(windows)]
fn report_shared_reader_failure(
    dir: &Dir,
    name: &str,
    failure: &io::Error,
    attempt: u32,
    elapsed: std::time::Duration,
) {
    let hash = Sha256Digest::from_bytes(Sha256::digest(name).into()).to_string();
    let volume = dir.try_clone().ok().map_or("unknown", |dir| {
        kvalah_platform::volume_kind(&dir.into_std_file())
    });
    eprintln!(
        "{}",
        serde_json::json!({
            "event":"storage_rename_observation","operation":"shared_reader_replace",
            "phase":"rename","record":&hash[..16],"raw_os_error":failure.raw_os_error(),
            "kind":format!("{:?}", failure.kind()),"attempt":attempt,
            "elapsed_us":elapsed.as_micros(),"volume":volume
        })
    );
}

#[cfg(windows)]
fn diagnose_rename(
    dir: &Dir,
    staged: &str,
    name: &str,
    error: &io::Error,
    attempt: u32,
    elapsed: std::time::Duration,
) {
    use cap_std::fs::OpenOptionsExt;
    // Open with DELETE access to distinguish a sharing violation from a
    // denied ACL. The probe never renames or removes either file.
    let probe = |entry| {
        let mut options = OpenOptions::new();
        const DELETE: u32 = 0x0001_0000;
        options
            .read(true)
            .access_mode(DELETE)
            .follow(FollowSymlinks::No);
        match dir.open_with(entry, &options) {
            Ok(_) => serde_json::json!({"state":"opened"}),
            Err(error) => serde_json::json!({"state":"failed","os_code":error.raw_os_error()}),
        }
    };
    let hash = Sha256Digest::from_bytes(Sha256::digest(name).into()).to_string();
    let volume = dir.try_clone().ok().map_or("unknown", |dir| {
        kvalah_platform::volume_kind(&dir.into_std_file())
    });
    eprintln!(
        "{}",
        serde_json::json!({
            "event":"storage_rename_observation","operation":"atomic_replace","phase":"rename",
            "record":&hash[..16],"raw_os_error":error.raw_os_error(),"attempt":attempt,
            "elapsed_us":elapsed.as_micros(),"volume":volume,
            "target_delete_access":probe(name),"staged_delete_access":probe(staged),
            "classification":replacement_conflict(dir,name,error)
        })
    );
}

fn replacement_conflict(dir: &Dir, name: &str, error: &io::Error) -> &'static str {
    let metadata = dir.symlink_metadata(name).ok();
    if let Some(metadata) = metadata {
        if !metadata.is_file() || metadata.is_symlink() {
            return "invalid_target";
        }
        #[cfg(windows)]
        {
            use cap_std::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return "invalid_target";
            }
        }
        if metadata.permissions().readonly() {
            return "read_only_target";
        }
    }
    match error.raw_os_error() {
        Some(32 | 33) if cfg!(windows) => "sharing_or_lock_violation",
        Some(5) if cfg!(windows) => "access_denied_unclassified",
        _ => "rename_failed",
    }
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

#[cfg(all(test, windows))]
#[test]
fn guarded_rename_accepts_only_delete_shared_readers() {
    use std::os::windows::fs::OpenOptionsExt;
    let temp = kvalah_platform::private_tempdir().unwrap();
    let dir = root(temp.path()).unwrap();
    let target = temp.path().join("record.json");
    std::fs::write(&target, b"acknowledged").unwrap();
    let mut staged = create_file(&dir, "staged.json").unwrap();
    staged.write_all(b"next").unwrap();
    staged.sync_all().unwrap();
    drop(staged);

    let reader = |share| {
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(share)
            .open(&target)
            .unwrap()
    };
    let exclusive = reader(1 | 2);
    assert_eq!(
        shared_reader_stage(&dir, "staged.json", "record.json", b"next")
            .unwrap_err()
            .raw_os_error(),
        Some(32),
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"acknowledged");
    drop(exclusive);

    let mut compatible = reader(1 | 2 | 4);
    let (_guard, staged) =
        shared_reader_stage(&dir, "staged.json", "record.json", b"next").unwrap();
    kvalah_platform::replace_with_shared_readers(&staged, "record.json").unwrap();
    let mut read = Vec::new();
    compatible.read_to_end(&mut read).unwrap();
    assert_eq!(read, b"acknowledged");
    assert_eq!(std::fs::read(&target).unwrap(), b"next");
    assert!(!temp.path().join("staged.json").exists());
}
