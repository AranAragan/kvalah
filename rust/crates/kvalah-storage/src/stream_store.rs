use crate::{Artifact, Result, err, files, io_error};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use kvalah_core::{ErrorCode, Sha256Digest};
use kvalah_protocol::hash::sha256;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    time::Instant,
};

const LIMIT: u64 = 32 * 1024 * 1024 * 1024;
const MAX_PARTS: usize = 8192;
const MAX_LEDGER: u64 = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamLayout {
    pub sha256: Sha256Digest,
    pub bytes: u64,
    pub chunk_bytes: u64,
    pub parts: Vec<Artifact>,
}

impl StreamLayout {
    pub fn index(reader: &mut (impl Read + Seek), limit: u64) -> Result<Self> {
        const CHUNK: u64 = 4 << 20;
        let bytes = reader.seek(SeekFrom::End(0)).map_err(io_error)?;
        if bytes == 0 || bytes > limit.min(LIMIT) {
            return Err(err(ErrorCode::TooLarge, "invalid streamed artifact size"));
        }
        reader.seek(SeekFrom::Start(0)).map_err(io_error)?;
        let mut parts = Vec::new();
        let mut whole = Sha256::new();
        let mut buffer = vec![0; CHUNK as usize];
        for offset in (0..bytes).step_by(CHUNK as usize) {
            let size = CHUNK.min(bytes - offset);
            let block = &mut buffer[..size as usize];
            reader.read_exact(block).map_err(io_error)?;
            whole.update(&*block);
            parts.push(Artifact {
                sha256: sha256(block),
                bytes: size,
            });
        }
        if reader.seek(SeekFrom::End(0)).map_err(io_error)? != bytes {
            return Err(err(
                ErrorCode::HashMismatch,
                "artifact size changed during indexing",
            ));
        }
        reader.seek(SeekFrom::Start(0)).map_err(io_error)?;
        Ok(Self {
            sha256: Sha256Digest::from_bytes(whole.finalize().into()),
            bytes,
            chunk_bytes: CHUNK,
            parts,
        })
    }

    pub fn validate(&self) -> Result<()> {
        const ALLOWED: [u64; 5] = [256 << 10, 512 << 10, 1024 << 10, 2048 << 10, 4096 << 10];
        if self.bytes == 0
            || self.bytes > LIMIT
            || !ALLOWED.contains(&self.chunk_bytes)
            || self.parts.len() > MAX_PARTS
            || self.parts.len() as u64 != self.bytes.div_ceil(self.chunk_bytes)
        {
            return Err(err(
                ErrorCode::InvalidSchema,
                "invalid streamed artifact layout",
            ));
        }
        if self.parts.iter().enumerate().any(|(i, p)| {
            p.bytes != (self.bytes - i as u64 * self.chunk_bytes).min(self.chunk_bytes)
        }) {
            return Err(err(
                ErrorCode::InvalidSchema,
                "streamed artifact part length differs",
            ));
        }
        Ok(())
    }

    pub fn read_part(&self, reader: &mut (impl Read + Seek), index: usize) -> Result<Vec<u8>> {
        self.validate()?;
        let part = self
            .parts
            .get(index)
            .ok_or_else(|| err(ErrorCode::ForbiddenScope, "part is outside this artifact"))?;
        if reader.seek(SeekFrom::End(0)).map_err(io_error)? != self.bytes {
            return Err(err(ErrorCode::HashMismatch, "artifact length differs"));
        }
        reader
            .seek(SeekFrom::Start(self.chunk_bytes * index as u64))
            .map_err(io_error)?;
        let mut data = vec![0; part.bytes as usize];
        reader.read_exact(&mut data).map_err(io_error)?;
        if sha256(&data) != part.sha256 {
            return Err(err(ErrorCode::HashMismatch, "artifact part digest differs"));
        }
        Ok(data)
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct StreamReceipt {
    pub reused: usize,
    pub received: usize,
    pub wire_bytes: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct StreamTimings {
    pub read_ms: f64,
    pub hash_ms: f64,
    pub write_ms: f64,
    pub data_sync_ms: f64,
    pub ledger_replace_ms: f64,
    pub atomic_publish_ms: f64,
    pub directory_sync_ms: f64,
}

pub(crate) fn timed<T>(elapsed: Option<&mut f64>, operation: impl FnOnce() -> T) -> T {
    match elapsed {
        Some(ms) => {
            let started = Instant::now();
            let result = operation();
            *ms += started.elapsed().as_secs_f64() * 1000.;
            result
        }
        None => operation(),
    }
}

#[derive(Deserialize, Serialize)]
struct Ledger {
    bytes: u64,
    chunk_bytes: u64,
    received: BTreeSet<usize>,
}

pub struct StreamStore {
    root: Dir,
    lock: Dir,
    quota: u64,
}

impl StreamStore {
    pub fn open(root: &Path, quota: u64) -> Result<Self> {
        if quota == 0 {
            return Err(err(ErrorCode::DiskSpace, "stream store quota is empty"));
        }
        let root = files::root(root)?;
        let lock = files::ensure_dir(&root, "locks")?;
        Ok(Self { root, lock, quota })
    }

    pub fn contents(&self, layout: &StreamLayout) -> Result<File> {
        layout.validate()?;
        let mut file = files::regular(&self.root, &layout.sha256.to_string())?;
        crate::cas::verify(
            &mut file,
            Artifact {
                sha256: layout.sha256,
                bytes: layout.bytes,
            },
        )?;
        Ok(file)
    }

    pub fn receive(
        &self,
        layout: &StreamLayout,
        fetch: impl FnMut(usize, Artifact) -> Result<Vec<u8>>,
    ) -> Result<StreamReceipt> {
        self.receive_profiled(layout, fetch, None)
    }

    /// Diagnostics for the same durable receive path used by the Worker.
    /// A supplied fetch function returns the requested bytes; its time is charged to read.
    pub fn receive_profiled(
        &self,
        layout: &StreamLayout,
        mut fetch: impl FnMut(usize, Artifact) -> Result<Vec<u8>>,
        mut timings: Option<&mut StreamTimings>,
    ) -> Result<StreamReceipt> {
        layout.validate()?;
        // Reserve quota and serialize ledger writers across the participating
        // Rust processes. Legacy Node uses a fenced profile during handoff.
        let lock = self.lock_file()?;
        let digest = layout.sha256.to_string();
        match self.contents(layout) {
            Ok(_) => {
                return Ok(StreamReceipt {
                    reused: layout.parts.len(),
                    received: 0,
                    wire_bytes: 0,
                });
            }
            Err(e) if e.code == ErrorCode::NotFound => (),
            Err(e) => return Err(e),
        }
        let partial = format!("{digest}.partial");
        let ledger_name = format!("{digest}.json");
        self.check_quota(layout, &ledger_name)?;
        let mut ledger = match files::read_bounded(&self.root, &ledger_name, MAX_LEDGER) {
            Ok(bytes) => {
                let old: Ledger = serde_json::from_slice(&bytes)
                    .map_err(|_| err(ErrorCode::HashMismatch, "partial upload ledger invalid"))?;
                if old.bytes != layout.bytes
                    || old.chunk_bytes != layout.chunk_bytes
                    || old.received.iter().any(|&i| i >= layout.parts.len())
                {
                    return Err(err(
                        ErrorCode::HashMismatch,
                        "partial upload ledger differs from expected layout",
                    ));
                }
                old
            }
            Err(e) if e.code == ErrorCode::NotFound => Ledger {
                bytes: layout.bytes,
                chunk_bytes: layout.chunk_bytes,
                received: BTreeSet::new(),
            },
            Err(e) => return Err(e),
        };
        let mut file = match files::create_file(&self.root, &partial) {
            Ok(f) => {
                ledger.received.clear();
                f
            }
            Err(e) if e.code == ErrorCode::Conflict => open_rw(&self.root, &partial)?,
            Err(e) => return Err(e),
        };
        timed(
            timings.as_deref_mut().map(|p| &mut p.ledger_replace_ms),
            || self.write_ledger(&ledger_name, &ledger),
        )?;
        let mut result = StreamReceipt {
            reused: 0,
            received: 0,
            wire_bytes: 0,
        };
        for (index, part) in layout.parts.iter().copied().enumerate() {
            let offset = index as u64 * layout.chunk_bytes;
            if ledger.received.contains(&index)
                && file.metadata().map_err(io_error)?.len() >= offset + part.bytes
            {
                let mut bytes = vec![0; part.bytes as usize];
                timed(timings.as_deref_mut().map(|p| &mut p.read_ms), || {
                    file.seek(SeekFrom::Start(offset))?;
                    file.read_exact(&mut bytes)
                })
                .map_err(io_error)?;
                if timed(timings.as_deref_mut().map(|p| &mut p.hash_ms), || {
                    sha256(&bytes)
                }) == part.sha256
                {
                    result.reused += 1;
                    continue;
                }
            }
            let bytes = timed(timings.as_deref_mut().map(|p| &mut p.read_ms), || {
                fetch(index, part)
            })?;
            if bytes.len() as u64 != part.bytes
                || timed(timings.as_deref_mut().map(|p| &mut p.hash_ms), || {
                    sha256(&bytes)
                }) != part.sha256
            {
                return Err(err(
                    ErrorCode::ChunkRetry,
                    "streamed artifact part digest differs",
                ));
            }
            timed(timings.as_deref_mut().map(|p| &mut p.write_ms), || {
                file.seek(SeekFrom::Start(offset))?;
                file.write_all(&bytes)
            })
            .map_err(io_error)?;
            timed(timings.as_deref_mut().map(|p| &mut p.data_sync_ms), || {
                file.sync_all()
            })
            .map_err(io_error)?;
            ledger.received.insert(index);
            timed(
                timings.as_deref_mut().map(|p| &mut p.ledger_replace_ms),
                || self.write_ledger(&ledger_name, &ledger),
            )?;
            result.received += 1;
            result.wire_bytes += part.bytes;
        }
        timed(timings.as_deref_mut().map(|p| &mut p.write_ms), || {
            file.set_len(layout.bytes)
        })
        .map_err(io_error)?;
        crate::cas::verify_profiled(
            &mut file,
            Artifact {
                sha256: layout.sha256,
                bytes: layout.bytes,
            },
            timings.as_deref_mut(),
        )?;
        timed(timings.as_deref_mut().map(|p| &mut p.data_sync_ms), || {
            file.sync_all()
        })
        .map_err(io_error)?;
        drop(file);
        match timed(
            timings.as_deref_mut().map(|p| &mut p.atomic_publish_ms),
            || self.root.hard_link(&partial, &self.root, &digest),
        ) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                self.contents(layout)?;
            }
            Err(e) => return Err(io_error(e)),
        }
        timed(
            timings.as_deref_mut().map(|p| &mut p.directory_sync_ms),
            || files::sync_directory(&self.root),
        )?;
        self.root.remove_file(&partial).map_err(io_error)?;
        self.root.remove_file(&ledger_name).map_err(io_error)?;
        timed(timings.map(|p| &mut p.directory_sync_ms), || {
            files::sync_directory(&self.root)
        })?;
        drop(lock);
        Ok(result)
    }

    fn write_ledger(&self, name: &str, ledger: &Ledger) -> Result<()> {
        let bytes = serde_json::to_vec(ledger)
            .map_err(|_| err(ErrorCode::Internal, "partial transfer ledger encoding"))?;
        files::replace(&self.root, name, &bytes)
    }

    fn lock_file(&self) -> Result<File> {
        let file = match files::create_file(&self.lock, "quota") {
            Ok(file) => file,
            Err(e) if e.code == ErrorCode::Conflict => open_rw(&self.lock, "quota")?,
            Err(e) => return Err(e),
        };
        file.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => {
                err(ErrorCode::Conflict, "streamed artifact store is busy")
            }
            std::fs::TryLockError::Error(e) => io_error(e),
        })?;
        Ok(file)
    }

    fn check_quota(&self, layout: &StreamLayout, current: &str) -> Result<()> {
        let mut reserved = layout.bytes;
        if reserved > self.quota {
            return Err(err(ErrorCode::DiskSpace, "streamed artifact exceeds quota"));
        }
        for (i, entry) in self.root.entries().map_err(io_error)?.enumerate() {
            if i > 65_536 {
                return Err(err(
                    ErrorCode::TooLarge,
                    "streamed store entries exceed limit",
                ));
            }
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let size = if name.parse::<Sha256Digest>().is_ok() {
                files::regular(&self.root, name)?
                    .metadata()
                    .map_err(io_error)?
                    .len()
            } else if name != current
                && let Some(stem) = name.strip_suffix(".json")
                && stem.parse::<Sha256Digest>().is_ok()
            {
                match files::regular(&self.root, stem) {
                    Ok(_) => 0,
                    Err(e) if e.code == ErrorCode::NotFound => {
                        let raw = files::read_bounded(&self.root, name, MAX_LEDGER)?;
                        let ledger: Ledger = serde_json::from_slice(&raw).map_err(|_| {
                            err(ErrorCode::HashMismatch, "transfer reservation invalid")
                        })?;
                        ledger.bytes
                    }
                    Err(e) => return Err(e),
                }
            } else {
                0
            };
            reserved = reserved.saturating_add(size);
            if reserved > self.quota {
                return Err(err(
                    ErrorCode::DiskSpace,
                    "streamed artifact quota exhausted",
                ));
            }
        }
        Ok(())
    }
}

fn open_rw(root: &Dir, name: &str) -> Result<File> {
    files::regular(root, name)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).follow(FollowSymlinks::No);
    let fd = root.open_with(name, &options).map_err(io_error)?.into_std();
    if !fd.metadata().map_err(io_error)?.is_file() {
        return Err(err(ErrorCode::HashMismatch, "streamed object not regular"));
    }
    Ok(fd)
}
