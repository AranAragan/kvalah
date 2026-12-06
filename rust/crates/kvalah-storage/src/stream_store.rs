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
// One atomic replacement of the bounded ledger and room for filesystem metadata.
const DISK_HEADROOM: u64 = 2 * MAX_LEDGER;
pub(crate) const ALLOWED_PART_BYTES: [u64; 9] = [
    16 << 10,
    32 << 10,
    64 << 10,
    128 << 10,
    256 << 10,
    512 << 10,
    1024 << 10,
    2048 << 10,
    4096 << 10,
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamLayout {
    pub sha256: Sha256Digest,
    pub bytes: u64,
    pub chunk_bytes: u64,
    pub parts: Vec<Artifact>,
}

impl StreamLayout {
    pub fn digest(&self) -> Result<Sha256Digest> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)
            .map_err(|_| err(ErrorCode::InvalidSchema, "cannot encode artifact layout"))?;
        kvalah_protocol::hash::hash_json(&bytes, Default::default())
    }

    pub fn index(reader: &mut (impl Read + Seek), limit: u64) -> Result<Self> {
        Self::index_with_parts(reader, limit, 4 << 20)
    }

    pub fn index_preferred(
        reader: &mut (impl Read + Seek),
        limit: u64,
        preferred: u64,
    ) -> Result<Self> {
        let bytes = reader.seek(SeekFrom::End(0)).map_err(io_error)?;
        let min = preferred.max(bytes.div_ceil(MAX_PARTS as u64));
        let part = ALLOWED_PART_BYTES
            .into_iter()
            .find(|&width| width >= min)
            .ok_or_else(|| {
                err(
                    ErrorCode::TooLarge,
                    "preferred layout exceeds bounded part count",
                )
            })?;
        Self::index_with_parts(reader, limit, part)
    }

    /// Select a part width before signing the layout and granting access.
    pub fn index_with_parts(
        reader: &mut (impl Read + Seek),
        limit: u64,
        chunk_bytes: u64,
    ) -> Result<Self> {
        if !ALLOWED_PART_BYTES.contains(&chunk_bytes) {
            return Err(err(ErrorCode::InvalidSchema, "invalid artifact part width"));
        }
        let bytes = reader.seek(SeekFrom::End(0)).map_err(io_error)?;
        if bytes == 0 || bytes > limit.min(LIMIT) || bytes.div_ceil(chunk_bytes) > MAX_PARTS as u64
        {
            return Err(err(ErrorCode::TooLarge, "invalid streamed artifact size"));
        }
        reader.seek(SeekFrom::Start(0)).map_err(io_error)?;
        let mut parts = Vec::new();
        let mut whole = Sha256::new();
        let mut buffer = vec![0; chunk_bytes as usize];
        for offset in (0..bytes).step_by(chunk_bytes as usize) {
            let size = chunk_bytes.min(bytes - offset);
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
            chunk_bytes,
            parts,
        })
    }

    pub fn validate(&self) -> Result<()> {
        if self.bytes == 0
            || self.bytes > LIMIT
            || !ALLOWED_PART_BYTES.contains(&self.chunk_bytes)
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

#[derive(Clone, Copy, Debug)]
pub enum StreamEvent {
    Reused {
        index: usize,
        bytes: u64,
    },
    Durable {
        index: usize,
        bytes: u64,
    },
    DiskAdmission {
        additional_bytes: u64,
        available_bytes: u64,
        headroom_bytes: u64,
    },
}

type Observer = Box<dyn Fn(StreamEvent) + Send>;

#[derive(Default)]
struct ReceiveHooks<'a> {
    observe: Option<&'a dyn Fn(StreamEvent)>,
    admit: Option<&'a dyn Fn(u64) -> Result<()>>,
}

fn check_volume_space(lock: &File, additional: u64) -> Result<u64> {
    let available = kvalah_platform::volume_space(lock)
        .map_err(io_error)?
        .available;
    let available = u64::try_from(available).unwrap_or(u64::MAX);
    let required = additional.saturating_add(DISK_HEADROOM);
    if available < required {
        return Err(kvalah_core::KvalahError::new(
            ErrorCode::DiskSpace,
            format!("staging requires {required} additional bytes, {available} available"),
        ));
    }
    Ok(available)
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

impl Ledger {
    fn for_layout(mut self, layout: &StreamLayout) -> Result<Self> {
        if self.bytes != layout.bytes
            || !ALLOWED_PART_BYTES.contains(&self.chunk_bytes)
            || self
                .received
                .iter()
                .any(|&i| i as u64 >= self.bytes.div_ceil(self.chunk_bytes))
        {
            return Err(err(
                ErrorCode::HashMismatch,
                "partial upload ledger differs from expected artifact",
            ));
        }
        if self.chunk_bytes != layout.chunk_bytes {
            let old_width = self.chunk_bytes;
            let reused = layout
                .parts
                .iter()
                .enumerate()
                .filter_map(|(i, part)| {
                    let start = layout.chunk_bytes * i as u64;
                    let range = start / old_width..=(start + part.bytes - 1) / old_width;
                    range
                        .map(|slot| slot as usize)
                        .all(|slot| self.received.contains(&slot))
                        .then_some(i)
                })
                .collect();
            self.chunk_bytes = layout.chunk_bytes;
            self.received = reused;
        }
        Ok(self)
    }
}

pub struct StreamStore {
    root: Dir,
    lock: Dir,
    quota: u64,
    staging: bool,
}

impl StreamStore {
    pub fn open(root: &Path, quota: u64) -> Result<Self> {
        Self::open_with_scope(root, quota, false)
    }

    /// A private staging directory retains authorised layouts under a shared quota.
    /// Never open a shared CAS or an existing multi-artifact store in this mode.
    pub fn open_staging(root: &Path, quota: u64) -> Result<Self> {
        Self::open_with_scope(root, quota, true)
    }

    fn open_with_scope(root: &Path, quota: u64, staging: bool) -> Result<Self> {
        if quota == 0 {
            return Err(err(ErrorCode::DiskSpace, "stream store quota is empty"));
        }
        let root = files::root(root)?;
        let lock = files::ensure_dir(&root, "locks")?;
        Ok(Self {
            root,
            lock,
            quota,
            staging,
        })
    }

    pub fn contents(&self, layout: &StreamLayout) -> Result<File> {
        let _quota = self.lock_file()?;
        let file = self.verified_contents(layout)?;
        self.finish_publication(&layout.sha256.to_string(), None)?;
        Ok(file)
    }

    fn verified_contents(&self, layout: &StreamLayout) -> Result<File> {
        layout.validate()?;
        let mut file = files::regular(&self.root, &layout.sha256.to_string())?;
        file.try_lock_shared()
            .map_err(|_| err(ErrorCode::Conflict, "staged contents are busy"))?;
        crate::cas::verify(
            &mut file,
            Artifact {
                sha256: layout.sha256,
                bytes: layout.bytes,
            },
        )?;
        Ok(file)
    }

    /// Record that a complete artifact has been materialized by its consumer.
    /// Active readers retain a shared lock even after this marker is written.
    pub fn retire(&self, layout: &StreamLayout) -> Result<()> {
        if !self.staging {
            return Err(err(
                ErrorCode::ForbiddenScope,
                "retirement is limited to private staging",
            ));
        }
        let _quota = self.lock_file()?;
        layout.validate()?;
        let digest = layout.sha256.to_string();
        let file = files::regular(&self.root, &digest)?;
        if file.metadata().map_err(io_error)?.len() != layout.bytes {
            return Err(err(
                ErrorCode::HashMismatch,
                "cannot retire incomplete artifact",
            ));
        }
        files::replace(&self.root, &format!("{digest}.retired"), digest.as_bytes())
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
        fetch: impl FnMut(usize, Artifact) -> Result<Vec<u8>>,
        timings: Option<&mut StreamTimings>,
    ) -> Result<StreamReceipt> {
        self.receive_parts(layout, fetch, || 1, timings, false, ReceiveHooks::default())
            .map(|(receipt, _)| receipt)
    }

    /// Request one part at a time while all files, hashes and barriers run
    /// off the asynchronous executor. Dropping the caller closes the bridge
    /// and leaves only the last durably recorded group for the next receiver.
    pub async fn receive_async<E, Fetch, Pending>(
        self: std::sync::Arc<Self>,
        layout: StreamLayout,
        group: impl Fn() -> usize + Send + 'static,
        fetch: Fetch,
    ) -> std::result::Result<(StreamReceipt, File), E>
    where
        E: From<kvalah_core::KvalahError>,
        Fetch: FnMut(usize, Artifact) -> Pending,
        Pending: std::future::Future<Output = std::result::Result<Vec<u8>, E>>,
    {
        self.receive_async_inner(layout, group, fetch, None, None, None)
            .await
            .map(|(receipt, file, _)| (receipt, file))
    }

    pub async fn receive_async_profiled<E, Fetch, Pending>(
        self: std::sync::Arc<Self>,
        layout: StreamLayout,
        group: impl Fn() -> usize + Send + 'static,
        fetch: Fetch,
    ) -> std::result::Result<(StreamReceipt, File, Option<StreamTimings>), E>
    where
        E: From<kvalah_core::KvalahError>,
        Fetch: FnMut(usize, Artifact) -> Pending,
        Pending: std::future::Future<Output = std::result::Result<Vec<u8>, E>>,
    {
        self.receive_async_inner(
            layout,
            group,
            fetch,
            Some(StreamTimings::default()),
            None,
            None,
        )
        .await
    }

    pub async fn receive_async_observed<E, Fetch, Pending>(
        self: std::sync::Arc<Self>,
        layout: StreamLayout,
        fetch: Fetch,
        observe: impl Fn(StreamEvent) + Send + 'static,
        admit: impl Fn(u64) -> std::result::Result<(), E> + Sync,
    ) -> std::result::Result<(StreamReceipt, File), E>
    where
        E: From<kvalah_core::KvalahError>,
        Fetch: FnMut(usize, Artifact) -> Pending,
        Pending: std::future::Future<Output = std::result::Result<Vec<u8>, E>>,
    {
        self.receive_async_inner(
            layout,
            || 1,
            fetch,
            None,
            Some(Box::new(observe)),
            Some(&admit),
        )
        .await
        .map(|(receipt, file, _)| (receipt, file))
    }

    async fn receive_async_inner<E, Fetch, Pending>(
        self: std::sync::Arc<Self>,
        layout: StreamLayout,
        group: impl Fn() -> usize + Send + 'static,
        mut fetch: Fetch,
        mut timings: Option<StreamTimings>,
        observer: Option<Observer>,
        admit: Option<&(dyn Fn(u64) -> std::result::Result<(), E> + Sync)>,
    ) -> std::result::Result<(StreamReceipt, File, Option<StreamTimings>), E>
    where
        E: From<kvalah_core::KvalahError>,
        Fetch: FnMut(usize, Artifact) -> Pending,
        Pending: std::future::Future<Output = std::result::Result<Vec<u8>, E>>,
    {
        use tokio::sync::{mpsc, oneshot};
        enum Request {
            Budget(u64, oneshot::Sender<Result<()>>),
            Part(usize, Artifact, oneshot::Sender<Result<Vec<u8>>>),
        }
        let (send, mut requests) = mpsc::channel(1);
        let check_budget = admit.is_some();
        let stopped = || err(ErrorCode::Stopped, "stream receiver disconnected");
        let task = tokio::task::spawn_blocking(move || {
            let budget = |remaining| {
                let (response, wait) = oneshot::channel();
                send.blocking_send(Request::Budget(remaining, response))
                    .map_err(|_| stopped())?;
                wait.blocking_recv().map_err(|_| stopped())?
            };
            self.receive_parts(
                &layout,
                |index, part| {
                    let (response, wait) = oneshot::channel();
                    send.blocking_send(Request::Part(index, part, response))
                        .map_err(|_| stopped())?;
                    wait.blocking_recv().map_err(|_| stopped())?
                },
                group,
                timings.as_mut(),
                true,
                ReceiveHooks {
                    observe: observer
                        .as_deref()
                        .map(|observe| observe as &dyn Fn(StreamEvent)),
                    admit: check_budget.then_some(&budget),
                },
            )
            .map(|(receipt, file)| (receipt, file, timings))
        });
        let mut failure = None;
        while let Some(request) = requests.recv().await {
            let (index, part, response) = match request {
                Request::Budget(remaining, response) => {
                    match admit.expect("budget hook")(remaining) {
                        Ok(()) => {
                            if response.send(Ok(())).is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            failure = Some(error);
                            let _ = response.send(Err(stopped()));
                            break;
                        }
                    }
                    continue;
                }
                Request::Part(index, part, response) => (index, part, response),
            };
            match fetch(index, part).await {
                Ok(bytes) => {
                    if response.send(Ok(bytes)).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    failure = Some(error);
                    let _ = response.send(Err(stopped()));
                    break;
                }
            }
        }
        drop(requests);
        let stored = task.await.map_err(|_| stopped())?;
        if let Some(error) = failure {
            return Err(error);
        }
        let (receipt, file, timings) = stored?;
        Ok((receipt, file.ok_or_else(stopped)?, timings))
    }

    fn receive_parts(
        &self,
        layout: &StreamLayout,
        mut fetch: impl FnMut(usize, Artifact) -> Result<Vec<u8>>,
        group: impl Fn() -> usize,
        mut timings: Option<&mut StreamTimings>,
        return_file: bool,
        hooks: ReceiveHooks<'_>,
    ) -> Result<(StreamReceipt, Option<File>)> {
        let observe = |event| {
            if let Some(observer) = hooks.observe {
                observer(event);
            }
        };
        layout.validate()?;
        // Reserve quota and serialize ledger writers across the participating
        // Rust processes. Legacy Node uses a fenced profile during handoff.
        let lock = self.lock_file()?;
        let digest = layout.sha256.to_string();
        if self.staging {
            self.clean_temporary_writes()?;
        }
        match self.verified_contents(layout) {
            Ok(file) => {
                if let Some(admit) = hooks.admit {
                    admit(0)?;
                }
                self.finish_publication(&digest, timings.as_deref_mut())?;
                if hooks.observe.is_some() {
                    for (index, part) in layout.parts.iter().enumerate() {
                        observe(StreamEvent::Reused {
                            index,
                            bytes: part.bytes,
                        });
                    }
                }
                return Ok((
                    StreamReceipt {
                        reused: layout.parts.len(),
                        received: 0,
                        wire_bytes: 0,
                    },
                    return_file.then_some(file),
                ));
            }
            Err(e) if e.code == ErrorCode::NotFound => (),
            Err(e) => return Err(e),
        }
        let partial = format!("{digest}.partial");
        let ledger_name = format!("{digest}.json");
        let mut ledger = match files::read_bounded(&self.root, &ledger_name, MAX_LEDGER) {
            Ok(bytes) => {
                let old: Ledger = serde_json::from_slice(&bytes)
                    .map_err(|_| err(ErrorCode::HashMismatch, "partial upload ledger invalid"))?;
                old.for_layout(layout)?
            }
            Err(e) if e.code == ErrorCode::NotFound => Ledger {
                bytes: layout.bytes,
                chunk_bytes: layout.chunk_bytes,
                received: BTreeSet::new(),
            },
            Err(e) => return Err(e),
        };
        if let Some(admit) = hooks.admit {
            let mut reused = 0_u64;
            if !ledger.received.is_empty() {
                match files::regular(&self.root, &partial) {
                    Ok(mut file) => {
                        let length = file.metadata().map_err(io_error)?.len();
                        let mut verified = BTreeSet::new();
                        let mut bytes = vec![0; layout.chunk_bytes as usize];
                        for &index in &ledger.received {
                            let part = layout.parts[index];
                            let offset = index as u64 * layout.chunk_bytes;
                            if length < offset + part.bytes {
                                continue;
                            }
                            let bytes = &mut bytes[..part.bytes as usize];
                            file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
                            file.read_exact(bytes).map_err(io_error)?;
                            if sha256(bytes) == part.sha256 {
                                reused += part.bytes;
                                verified.insert(index);
                            }
                        }
                        ledger.received = verified;
                    }
                    Err(e) if e.code == ErrorCode::NotFound => ledger.received.clear(),
                    Err(e) => return Err(e),
                }
            }
            // The verified parts already occupy disk. Hard-link publication
            // does not allocate another copy. Charge unverified holes and replacements.
            let additional = layout.bytes - reused;
            let available = check_volume_space(&lock, additional)?;
            observe(StreamEvent::DiskAdmission {
                additional_bytes: additional,
                available_bytes: available,
                headroom_bytes: DISK_HEADROOM,
            });
            admit(additional)?;
        }
        match self.check_quota(layout, &ledger_name) {
            Err(e)
                if e.code == ErrorCode::DiskSpace && self.staging && layout.bytes <= self.quota =>
            {
                self.collect_retired(&digest)?;
                self.check_quota(layout, &ledger_name)?;
            }
            result => result?,
        }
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
        let mut pending = Vec::with_capacity(4);
        for (index, part) in layout.parts.iter().copied().enumerate() {
            let offset = index as u64 * layout.chunk_bytes;
            if ledger.received.contains(&index) && hooks.admit.is_some() {
                result.reused += 1;
                observe(StreamEvent::Reused {
                    index,
                    bytes: part.bytes,
                });
                continue;
            }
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
                    observe(StreamEvent::Reused {
                        index,
                        bytes: part.bytes,
                    });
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
            if hooks.admit.is_some() {
                // A process on the same volume can consume free space in flight.
                // Leave the previous durable ledger intact if the write cannot fit.
                check_volume_space(&lock, part.bytes)?;
            }
            timed(timings.as_deref_mut().map(|p| &mut p.write_ms), || {
                file.seek(SeekFrom::Start(offset))?;
                file.write_all(&bytes)
            })
            .map_err(io_error)?;
            ledger.received.insert(index);
            pending.push(StreamEvent::Durable {
                index,
                bytes: part.bytes,
            });
            if pending.len() >= group().clamp(1, 4) {
                self.commit_group(&file, &ledger_name, &ledger, timings.as_deref_mut())?;
                pending.drain(..).for_each(observe);
            }
            result.received += 1;
            result.wire_bytes += part.bytes;
        }
        if !pending.is_empty() {
            self.commit_group(&file, &ledger_name, &ledger, timings.as_deref_mut())?;
            pending.into_iter().for_each(observe);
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
                self.verified_contents(layout)?;
            }
            Err(e) => return Err(io_error(e)),
        }
        self.finish_publication(&digest, timings)?;
        let ready = if return_file {
            let file = files::regular(&self.root, &digest)?;
            file.try_lock_shared()
                .map_err(|_| err(ErrorCode::Conflict, "staged contents are busy"))?;
            Some(file)
        } else {
            None
        };
        drop(lock);
        Ok((result, ready))
    }

    fn commit_group(
        &self,
        file: &File,
        name: &str,
        ledger: &Ledger,
        mut timings: Option<&mut StreamTimings>,
    ) -> Result<()> {
        timed(timings.as_deref_mut().map(|p| &mut p.data_sync_ms), || {
            file.sync_all()
        })
        .map_err(io_error)?;
        timed(timings.map(|p| &mut p.ledger_replace_ms), || {
            self.write_ledger(name, ledger)
        })
    }

    /// The quota lock is held and the final contents have been verified.
    fn finish_publication(
        &self,
        digest: &str,
        mut timings: Option<&mut StreamTimings>,
    ) -> Result<()> {
        let mut present = Vec::new();
        for suffix in ["partial", "json"] {
            let name = format!("{digest}.{suffix}");
            match self.root.symlink_metadata(&name) {
                Ok(metadata) if metadata.is_file() => present.push(name),
                Ok(_) => {
                    return Err(err(
                        ErrorCode::HashMismatch,
                        "invalid artifact recovery file",
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(io_error(error)),
            }
        }
        if present.is_empty() {
            return Ok(());
        }
        // A crash may have happened before the link reached the directory.
        timed(
            timings.as_deref_mut().map(|p| &mut p.directory_sync_ms),
            || files::sync_directory(&self.root),
        )?;
        for name in present {
            self.root.remove_file(&name).map_err(io_error)?;
        }
        timed(timings.map(|p| &mut p.directory_sync_ms), || {
            files::sync_directory(&self.root)
        })
    }

    fn clean_temporary_writes(&self) -> Result<()> {
        let mut changed = false;
        for (index, entry) in self.root.entries().map_err(io_error)?.enumerate() {
            if index >= MAX_PARTS {
                return Err(err(ErrorCode::TooLarge, "staging directory exceeds limit"));
            }
            let name = entry.map_err(io_error)?.file_name();
            let Some(name) = name.to_str() else { continue };
            let abandoned = name
                .strip_prefix("writing-")
                .is_some_and(|n| n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()));
            if abandoned {
                drop(files::regular(&self.root, name)?);
                self.root.remove_file(name).map_err(io_error)?;
                changed = true;
            }
        }
        if changed {
            files::sync_directory(&self.root)?;
        }
        Ok(())
    }

    /// The quota lock serializes new readers and staging writers with collection.
    /// An existing reader makes the nonblocking exclusive lock fail.
    fn collect_retired(&self, keep: &str) -> Result<()> {
        let mut changed = false;
        for (index, entry) in self.root.entries().map_err(io_error)?.enumerate() {
            if index >= MAX_PARTS {
                return Err(err(ErrorCode::TooLarge, "staging directory exceeds limit"));
            }
            let name = entry.map_err(io_error)?.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(digest) = name.strip_suffix(".retired") else {
                continue;
            };
            if digest == keep
                || digest.parse::<Sha256Digest>().is_err()
                || files::read_bounded(&self.root, name, 64)? != digest.as_bytes()
            {
                continue;
            }
            // A crash between publication and journal removal can leave both
            // names present. Such a digest still belongs to recovery.
            let absent = |suffix| {
                matches!(
                    self.root.symlink_metadata(format!("{digest}.{suffix}")),
                    Err(e) if e.kind() == io::ErrorKind::NotFound
                )
            };
            if !absent("partial") || !absent("json") {
                continue;
            }
            let object = match open_rw(&self.root, digest) {
                Ok(file) => Some(file),
                Err(e) if e.code == ErrorCode::NotFound => None,
                Err(e) => return Err(e),
            };
            if let Some(object) = object {
                match object.try_lock() {
                    Ok(()) => (),
                    Err(std::fs::TryLockError::WouldBlock) => continue,
                    Err(std::fs::TryLockError::Error(e)) => return Err(io_error(e)),
                }
                drop(object);
                self.root.remove_file(digest).map_err(io_error)?;
            }
            self.root.remove_file(name).map_err(io_error)?;
            changed = true;
        }
        if changed {
            files::sync_directory(&self.root)?;
        }
        Ok(())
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
