use crate::{
    Enrollment,
    task::{ARTIFACT_LIMIT, Task},
    wire::random,
};
use kvalah_core::{ErrorCode, KvalahError, Result, Timestamp};
use kvalah_governor::Ledger;
use kvalah_protocol::hash::sha256;
use kvalah_storage::{
    Backend, FileOutbox, Profile, ReservedTransaction, Storage, Store as Database, StreamStore,
    account_traffic, begin_storage_get, recover_storage_gets, refund_storage_get,
    refund_unsent_traffic, reserve_storage_get,
};
use kvalah_transport::CancellationToken;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

fn disk(_: io::Error) -> KvalahError {
    KvalahError::new(
        ErrorCode::DiskSpace,
        "laboratory Worker storage is unavailable",
    )
}

fn unsafe_file() -> KvalahError {
    KvalahError::new(
        ErrorCode::HashMismatch,
        "laboratory member changed or is not a regular file",
    )
}

pub(crate) struct Store {
    profile: Profile,
    storage: Storage,
    pub tasks: PathBuf,
    pub outbox: FileOutbox,
}

pub(super) struct StorageReadCharge {
    storage: Storage,
    key: kvalah_core::Sha256Digest,
    bytes: u64,
    before: std::time::Instant,
    stop: CancellationToken,
    compensation: Option<ReservedTransaction>,
}

impl StorageReadCharge {
    pub(super) fn request_id(&self) -> &kvalah_core::Sha256Digest {
        &self.key
    }

    fn check(&self) -> impl Fn() -> Result<()> + use<> {
        let before = self.before;
        let stop = self.stop.clone();
        move || {
            if stop.is_cancelled() {
                Err(KvalahError::new(
                    ErrorCode::Stopped,
                    "Storage GET cancelled",
                ))
            } else if std::time::Instant::now() >= before {
                Err(KvalahError::new(
                    ErrorCode::LeaseExpired,
                    "Storage GET authorization elapsed",
                ))
            } else {
                Ok(())
            }
        }
    }

    pub(super) async fn reserve(&self, at: Timestamp, limit: u64) -> Result<()> {
        let check = self.check();
        let (key, bytes) = (self.key, self.bytes);
        self.storage
            .transaction(Database::StoragePeer, move |tx| {
                check()?;
                reserve_storage_get(tx, key, bytes, at, limit)?;
                check()
            })?
            .resolve()
            .await
    }

    pub(super) async fn arm(&self) -> Result<u64> {
        let check = self.check();
        let (key, bytes) = (self.key, self.bytes);
        self.storage
            .transaction(Database::StoragePeer, move |tx| {
                check()?;
                let used = begin_storage_get(tx, key, bytes)?;
                check()?;
                Ok(used)
            })?
            .resolve()
            .await
    }

    pub(super) fn begin_http(&mut self) -> Result<()> {
        self.check()()?;
        self.compensation.take();
        Ok(())
    }
}

impl Drop for StorageReadCharge {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(slot) = self.compensation.take() {
            let (key, bytes) = (self.key, self.bytes);
            // The writer queue owns the operation even after the ticket is
            // dropped. Its position is after any outstanding reserve/arm.
            let _receipt = slot.transaction(Database::StoragePeer, move |tx| {
                refund_storage_get(tx, key, bytes)
            });
        }
    }
}

/// Check the durable Worker paths under the caller's existing writer locks.
pub fn unresolved_handoff(profile: &Profile) -> Result<bool> {
    let dir = kvalah_storage::Directory::open(profile.path())?;
    if dir
        .read("storage-last-interruption.json", 32 << 10)?
        .is_some()
    {
        // This is an observation of an interrupted lease, not an authority
        // acknowledgement. The interruption remains intact in the old profile.
        return Ok(true);
    }
    for name in [
        "outbox",
        "fusion-training-outbox",
        "fusion-evaluation-outbox",
    ] {
        match dir.child(name, false) {
            Ok(outbox) => {
                let paths = outbox.entries_bounded(4098)?;
                if paths.iter().any(|(name, kind)| {
                    name != "retained"
                        && name != "publication.lock"
                        && (*kind != "directory"
                            || name.parse::<kvalah_core::Sha256Digest>().is_err())
                }) || !FileOutbox::open(&profile.path().join(name))?
                    .recoverable()?
                    .is_empty()
                {
                    return Ok(true);
                }
            }
            Err(error) if error.code == ErrorCode::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

impl Store {
    pub fn open(profile: Profile) -> Result<Self> {
        let storage = Storage::open(profile.clone(), "rust05-worker", 32)?;
        let tasks = ensure_child(profile.path(), "tasks")?;
        let outbox = FileOutbox::open(&ensure_child(profile.path(), "outbox")?)?;
        Ok(Self {
            profile,
            storage,
            tasks,
            outbox,
        })
    }

    pub async fn close(&self) -> Result<()> {
        self.storage.close()?.resolve().await
    }

    pub fn enrollment(&self) -> Result<Enrollment> {
        self.verify()?;
        let bytes = bounded(&self.profile.path().join("worker-enrollment.json"), 4096)?;
        serde_json::from_slice(&bytes)
            .map_err(|_| KvalahError::new(ErrorCode::InvalidSchema, "invalid saved pairing"))
    }

    pub fn save_enrollment(&self, link: &Enrollment) -> Result<()> {
        self.verify()?;
        let bytes = serde_json::to_vec(link)
            .map_err(|_| KvalahError::new(ErrorCode::Internal, "could not encode pairing"))?;
        publish(self.profile.path(), "worker-enrollment.json", &bytes)
    }

    pub fn stage_enrollment(&self, link: &Enrollment) -> Result<crate::wire::PairStage> {
        use crate::wire::PairStage;
        self.verify()?;
        let dir = kvalah_storage::Directory::open(self.profile.path())?;
        let bytes = serde_json::to_vec(link)
            .map_err(|_| KvalahError::new(ErrorCode::Internal, "could not encode pairing"))?;
        if let Some(saved) = dir.read("worker-enrollment.json", 4096)? {
            let saved: Enrollment = serde_json::from_slice(&saved).map_err(|_| unsafe_file())?;
            if &saved != link {
                return Err(KvalahError::new(
                    ErrorCode::InviteReplace,
                    "pairing requires a separate Worker profile",
                ));
            }
            return Ok(PairStage::Enrolled);
        }
        let name = "worker-enrollment-staged.json";
        if let Some(staged) = dir.read(name, 4096)? {
            if staged != bytes {
                return Err(unsafe_file());
            }
            return Ok(PairStage::Recover);
        }
        dir.create(name, &bytes)?;
        Ok(PairStage::New)
    }

    pub fn prepare(&self, task: &Task, base: &[u8], rows: &[u8]) -> Result<PathBuf> {
        self.prepare_files(task.manifest.task_id.as_str(), base, rows)
    }
    pub fn prepare_files(&self, id: &str, base: &[u8], rows: &[u8]) -> Result<PathBuf> {
        self.verify()?;
        let dir = ensure_child(&self.tasks, id)?;
        publish(&dir, "base.safetensors", base)?;
        publish(&dir, "rows.json", rows)?;
        Ok(dir)
    }

    pub fn result(&self, directory: &Path) -> Result<Vec<u8>> {
        self.verify()?;
        bounded(&directory.join("update.safetensors"), ARTIFACT_LIMIT)
    }

    pub fn artifact_staging(&self, slot: &str, limit: u64) -> Result<StreamStore> {
        self.verify()?;
        let base = ensure_child(self.profile.path(), "artifact-staging")?;
        let slot = ensure_child(&base, slot)?;
        // Each artifact is still bound by its original cap. Reserve space for
        // interrupted and completed digests without recycling them on arrival.
        StreamStore::open_staging(&slot, limit.saturating_mul(4))
    }

    pub fn storage_pause_directory(&self) -> Result<kvalah_storage::Directory> {
        self.verify()?;
        kvalah_storage::Directory::open(self.profile.path())
    }

    pub fn training_outbox(&self) -> Result<FileOutbox> {
        self.verify()?;
        FileOutbox::open(&ensure_child(
            self.profile.path(),
            "fusion-training-outbox",
        )?)
    }

    pub fn training_step(
        &self,
        id: &kvalah_core::AssignmentId,
        step: u64,
        bytes: &[u8],
    ) -> Result<()> {
        self.verify()?;
        let dir = ensure_child(&self.tasks, id.as_str())?;
        publish(&dir, &format!("step-{step:03}.json"), bytes)
    }

    pub fn pin_training_authority(&self, key: &str) -> Result<()> {
        self.verify()?;
        publish(
            self.profile.path(),
            "fusion-training-authority",
            key.as_bytes(),
        )
    }

    pub fn verify_training_authority(&self, key: &str) -> Result<()> {
        self.verify()?;
        let path = self.profile.path().join("fusion-training-authority");
        if bounded(&path, 1024).is_ok_and(|pinned| pinned == key.as_bytes()) {
            Ok(())
        } else {
            Err(KvalahError::new(
                ErrorCode::BadSignature,
                "training authority differs from the pinned key",
            ))
        }
    }

    pub fn fusion_consent(&self, initial: bool) -> Result<bool> {
        self.verify()?;
        let path = self.profile.path().join("fusion-consent.json");
        match fs::symlink_metadata(&path) {
            Ok(_) => serde_json::from_slice(&bounded(&path, 8)?).map_err(|_| unsafe_file()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(initial),
            Err(e) => Err(disk(e)),
        }
    }

    pub fn save_fusion_consent(&self, enabled: bool) -> Result<()> {
        self.verify()?;
        replace(
            self.profile.path(),
            "fusion-consent.json",
            if enabled { b"true" } else { b"false" },
        )
    }

    pub(super) fn evaluation_volume_available(&self) -> Result<u64> {
        let dir = self.storage_pause_directory()?;
        let handle = dir.lock_file(".evaluation-volume")?;
        let space = kvalah_platform::volume_space(&handle).map_err(disk)?;
        u64::try_from(space.available).map_err(|_| {
            KvalahError::new(ErrorCode::DiskSpace, "Evaluation volume is not available")
        })
    }

    pub fn evaluation_outbox(&self) -> Result<FileOutbox> {
        self.verify()?;
        FileOutbox::open(&ensure_child(
            self.profile.path(),
            "fusion-evaluation-outbox",
        )?)
    }

    pub fn existing_evaluation_outbox(&self) -> Result<Option<FileOutbox>> {
        let root = kvalah_storage::Directory::open(self.profile.path())?;
        match root.child("fusion-evaluation-outbox", false) {
            Ok(_) => self.evaluation_outbox().map(Some),
            Err(error) if error.code == ErrorCode::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn pin_evaluation_authority(&self, key: &str) -> Result<()> {
        self.verify()?;
        publish(
            self.profile.path(),
            "fusion-evaluation-authority",
            key.as_bytes(),
        )
    }

    pub fn evaluation_authority(&self) -> Result<kvalah_core::Sha256Digest> {
        Ok(self.evaluation_signer()?.digest())
    }

    pub fn evaluation_signer(&self) -> Result<kvalah_security::PublicIdentity> {
        self.verify()?;
        let key = bounded(
            &self.profile.path().join("fusion-evaluation-authority"),
            512,
        )?;
        let spki = std::str::from_utf8(&key).map_err(|_| unsafe_file())?;
        kvalah_security::PublicIdentity::from_spki_b64(spki)
    }

    fn verify(&self) -> Result<()> {
        if self.profile.selector()?.backend != Backend::Rust {
            return Err(KvalahError::new(
                ErrorCode::Stale,
                "worker profile owner changed",
            ));
        }
        Ok(())
    }

    pub fn ledger(&self) -> Result<Ledger> {
        let path = self.profile.path().join("worker-ledger.json");
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Ledger::default()),
            Err(e) => Err(disk(e)),
            Ok(_) => serde_json::from_slice(&bounded(&path, 4096)?).map_err(|_| {
                KvalahError::new(ErrorCode::InvalidSchema, "invalid saved Governor ledger")
            }),
        }
    }

    pub fn save_ledger(&self, ledger: &Ledger) -> Result<()> {
        self.verify()?;
        let bytes = serde_json::to_vec(ledger).map_err(|_| {
            KvalahError::new(ErrorCode::Internal, "could not encode Governor ledger")
        })?;
        replace(self.profile.path(), "worker-ledger.json", &bytes)
    }

    pub async fn traffic_used(&self, at: Timestamp) -> Result<u64> {
        self.storage.read(Database::StoragePeer, move |db| {
            db.query_row("SELECT coalesce((SELECT bytes FROM traffic WHERE id=1 AND day>=strftime('%Y-%m-%d',?/1000,'unixepoch')),0)",
                [at.get()],|row| row.get(0)).map_err(|_| KvalahError::new(ErrorCode::Unavailable,"traffic ledger unavailable"))
        })?.resolve().await
    }

    #[cfg(test)]
    pub(crate) fn writer_for_test(&self) -> &Storage {
        &self.storage
    }

    pub async fn recover_storage_gets(&self) -> Result<()> {
        self.storage
            .transaction(Database::StoragePeer, |tx| recover_storage_gets(tx))?
            .resolve()
            .await
    }

    pub(super) fn storage_read_charge(
        &self,
        bytes: u64,
        before: std::time::Instant,
        stop: &CancellationToken,
    ) -> Result<StorageReadCharge> {
        let nonce = random::<24>().map_err(|_| {
            KvalahError::new(ErrorCode::Unavailable, "system randomness unavailable")
        })?;
        Ok(StorageReadCharge {
            storage: self.storage.clone(),
            key: sha256(&nonce),
            bytes,
            before,
            stop: stop.child_token(),
            compensation: Some(self.storage.reserve_transaction()?),
        })
    }

    pub async fn charge_transfer(&self, bytes: u64, at: Timestamp, limit: u64) -> Result<u64> {
        let id = random::<24>().map_err(|_| {
            KvalahError::new(ErrorCode::Unavailable, "system randomness unavailable")
        })?;
        self.storage
            .transaction(Database::StoragePeer, move |tx| {
                Ok(account_traffic(tx, sha256(&id), bytes, at, limit)?.consumed)
            })?
            .resolve()
            .await
    }

    pub async fn reserve_upload(
        &self,
        bytes: u64,
        at: Timestamp,
        limit: u64,
        before: std::time::Instant,
        stop: CancellationToken,
    ) -> Result<(kvalah_core::Sha256Digest, u64)> {
        let nonce = random::<24>().map_err(|_| {
            KvalahError::new(ErrorCode::Unavailable, "system randomness unavailable")
        })?;
        let key = sha256(&nonce);
        let check = move || {
            if stop.is_cancelled() {
                Err(KvalahError::new(
                    ErrorCode::Stopped,
                    "Fusion consent withdrawn",
                ))
            } else if std::time::Instant::now() >= before {
                Err(KvalahError::new(
                    ErrorCode::LeaseExpired,
                    "managed upload deadline elapsed",
                ))
            } else {
                Ok(())
            }
        };
        self.storage
            .transaction(Database::StoragePeer, move |tx| {
                check()?;
                let charge = account_traffic(tx, key, bytes, at, limit)?;
                check()?;
                Ok((key, charge.consumed))
            })?
            .resolve()
            .await
    }

    pub async fn refund_unsent_upload(
        &self,
        key: kvalah_core::Sha256Digest,
        bytes: u64,
    ) -> Result<u64> {
        self.storage
            .transaction(Database::StoragePeer, move |tx| {
                refund_unsent_traffic(tx, key, bytes)
            })?
            .resolve()
            .await
    }
}

fn is_plain(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        !meta.is_symlink() && meta.file_attributes() & 0x400 == 0
    }
    #[cfg(not(windows))]
    {
        !meta.is_symlink()
    }
}

fn ensure_child(parent: &Path, name: &str) -> Result<PathBuf> {
    let path = parent.join(name);
    match fs::create_dir(&path) {
        Ok(()) => sync_parent(parent)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(disk(error)),
    }
    let info = fs::symlink_metadata(&path).map_err(disk)?;
    if !is_plain(&info)
        || !info.is_dir()
        || path.canonicalize().map_err(disk)?.parent() != Some(parent)
    {
        return Err(unsafe_file());
    }
    Ok(path)
}

fn bounded(path: &Path, max: u64) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).map_err(disk)?;
    if !is_plain(&metadata) || !metadata.is_file() || metadata.len() > max {
        return Err(unsafe_file());
    }
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(disk)?
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(disk)?;
    if bytes.len() as u64 != metadata.len() {
        return Err(unsafe_file());
    }
    Ok(bytes)
}

fn publish(directory: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = directory.join(name);
    match fs::symlink_metadata(&path) {
        Ok(_) if sha256(&bounded(&path, bytes.len() as u64)?) == sha256(bytes) => return Ok(()),
        Ok(_) => return Err(unsafe_file()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(disk(e)),
    }
    replace(directory, name, bytes)
}

fn replace(directory: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = directory.join(name);
    let salt = random::<16>()
        .map_err(|_| KvalahError::new(ErrorCode::Unavailable, "system randomness unavailable"))?;
    let scratch = directory.join(format!("pending-{:032x}", u128::from_be_bytes(salt)));
    let result = (|| {
        let mut io = OpenOptions::new();
        io.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            io.mode(0o600);
        }
        let mut file = io.open(&scratch).map_err(disk)?;
        file.write_all(bytes).map_err(disk)?;
        file.sync_all().map_err(disk)?;
        drop(file);
        fs::rename(&scratch, &path).map_err(disk)?;
        sync_parent(directory)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&scratch);
    }
    result
}

fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(disk)?;
    #[cfg(windows)]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod quota_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn upload_reservation_after_cutoff_or_revoke_leaves_the_durable_budget_unchanged() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let profile = Profile::create(&temp.path().join("worker"), Backend::Rust).unwrap();
        let store = Store::open(profile).unwrap();
        let at = crate::execution::now_timestamp().unwrap();
        let expired = store
            .reserve_upload(16_384, at, 65_536, Instant::now(), CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(expired.code, ErrorCode::LeaseExpired);
        let stopped = CancellationToken::new();
        stopped.cancel();
        let cutoff = Instant::now() + Duration::from_secs(10);
        let revoked = store
            .reserve_upload(16_384, at, 65_536, cutoff, stopped)
            .await
            .unwrap_err();
        assert_eq!(revoked.code, ErrorCode::Stopped);
        assert_eq!(store.traffic_used(at).await.unwrap(), 0);

        let (attempt, used) = store
            .reserve_upload(16_384, at, 65_536, cutoff, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(used, 16_384);
        assert_eq!(
            store.refund_unsent_upload(attempt, 16_384).await.unwrap(),
            0
        );
        assert_eq!(
            store.refund_unsent_upload(attempt, 16_384).await.unwrap(),
            0
        );
        assert_eq!(store.traffic_used(at).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn storage_get_expiry_and_dropped_waiter_cannot_debit_a_delayed_writer() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let profile = Profile::create(&temp.path().join("worker"), Backend::Rust).unwrap();
        let store = Store::open(profile).unwrap();
        let at = crate::execution::now_timestamp().unwrap();
        for drop_waiter in [false, true] {
            let (release, blocked) = std::sync::mpsc::channel();
            let queue = store
                .storage
                .read(Database::StoragePeer, move |_| {
                    blocked.recv().unwrap();
                    Ok(())
                })
                .unwrap();
            let stop = CancellationToken::new();
            let cutoff = Instant::now() + Duration::from_millis(50);
            let charge = store.storage_read_charge(16_384, cutoff, &stop).unwrap();
            let mut reservation = Box::pin(charge.reserve(at, 65_536));
            assert!(
                tokio::time::timeout_at(tokio::time::Instant::from_std(cutoff), &mut reservation)
                    .await
                    .is_err()
            );
            if drop_waiter {
                drop(reservation);
                drop(charge);
                release.send(()).unwrap();
            } else {
                release.send(()).unwrap();
                assert_eq!(reservation.await.unwrap_err().code, ErrorCode::LeaseExpired);
                drop(charge);
            }
            queue.resolve().await.unwrap();
            assert_eq!(store.traffic_used(at).await.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn storage_get_cancelled_before_http_refunds_its_own_hold_once() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let profile = Profile::create(&temp.path().join("worker"), Backend::Rust).unwrap();
        let store = Store::open(profile).unwrap();
        let at = crate::execution::now_timestamp().unwrap();
        let stop = CancellationToken::new();
        let cutoff = Instant::now() + Duration::from_secs(10);
        let mut charge = store.storage_read_charge(16_384, cutoff, &stop).unwrap();
        charge.reserve(at, 32_768).await.unwrap();
        assert_eq!(store.traffic_used(at).await.unwrap(), 16_384);
        assert_eq!(charge.arm().await.unwrap(), 16_384);
        stop.cancel();
        assert_eq!(charge.begin_http().unwrap_err().code, ErrorCode::Stopped);
        let key = charge.key;
        drop(charge);
        assert_eq!(store.traffic_used(at).await.unwrap(), 0);
        assert_eq!(
            store
                .storage
                .transaction(Database::StoragePeer, move |tx| {
                    refund_storage_get(tx, key, 16_384)
                })
                .unwrap()
                .resolve()
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn armed_storage_get_refund_has_a_writer_slot_even_when_ordinary_queue_is_full() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let path = temp.path().join("worker");
        let store = Store::open(Profile::create(&path, Backend::Rust).unwrap()).unwrap();
        let at = crate::execution::now_timestamp().unwrap();
        let stop = CancellationToken::new();
        let cutoff = Instant::now() + Duration::from_secs(10);
        let mut charge = store.storage_read_charge(16_384, cutoff, &stop).unwrap();
        charge.reserve(at, 65_536).await.unwrap();
        assert_eq!(charge.arm().await.unwrap(), 16_384);
        let foreign = sha256(b"independent attempt");
        store
            .storage
            .transaction(Database::StoragePeer, move |tx| {
                account_traffic(tx, foreign, 8_192, at, 65_536)
            })
            .unwrap()
            .resolve()
            .await
            .unwrap();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let writer = store
            .storage
            .read(Database::StoragePeer, move |_| {
                entered.send(()).unwrap();
                blocked.recv().unwrap();
                Ok(())
            })
            .unwrap();
        waiting.await.unwrap();
        let mut queued = Vec::new();
        loop {
            match store.storage.read(Database::StoragePeer, |_| Ok(())) {
                Ok(ticket) => queued.push(ticket),
                Err(error) => {
                    assert_eq!(error.code, ErrorCode::RateLimited);
                    break;
                }
            }
        }
        let queued_count = queued.len();
        stop.cancel();
        let rejected = charge.begin_http();
        let key = charge.key;
        drop(charge);
        release.send(()).unwrap();
        assert_eq!(queued_count, 31);
        assert_eq!(rejected.unwrap_err().code, ErrorCode::Stopped);
        writer.resolve().await.unwrap();
        for ticket in queued {
            ticket.resolve().await.unwrap();
        }
        assert_eq!(store.traffic_used(at).await.unwrap(), 8_192);
        store.storage.close().unwrap().resolve().await.unwrap();
        drop(store);
        let restored = Store::open(Profile::open(&path).unwrap()).unwrap();
        restored.recover_storage_gets().await.unwrap();
        assert_eq!(
            restored
                .storage
                .transaction(Database::StoragePeer, move |tx| {
                    refund_storage_get(tx, key, 16_384)
                })
                .unwrap()
                .resolve()
                .await
                .unwrap(),
            8_192
        );
    }

    #[tokio::test]
    async fn storage_get_reopen_recovers_only_reservations_without_dispatch_intent() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let path = temp.path().join("worker");
        let store = Store::open(Profile::create(&path, Backend::Rust).unwrap()).unwrap();
        let at = crate::execution::now_timestamp().unwrap();
        let a = sha256(b"undispatched read");
        let b = sha256(b"uncertain response");
        store
            .storage
            .transaction(Database::StoragePeer, move |tx| {
                reserve_storage_get(tx, a, 16_384, at, 65_536)?;
                reserve_storage_get(tx, b, 16_384, at, 65_536)?;
                begin_storage_get(tx, b, 16_384)
            })
            .unwrap()
            .resolve()
            .await
            .unwrap();
        assert_eq!(store.traffic_used(at).await.unwrap(), 32_768);
        store.storage.close().unwrap().resolve().await.unwrap();
        drop(store);
        let restored = Store::open(Profile::open(&path).unwrap()).unwrap();
        restored.recover_storage_gets().await.unwrap();
        assert_eq!(restored.traffic_used(at).await.unwrap(), 16_384);
        restored.recover_storage_gets().await.unwrap();
        assert_eq!(restored.traffic_used(at).await.unwrap(), 16_384);
    }
}
