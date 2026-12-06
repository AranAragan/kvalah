use crate::{
    Artifact, Backend, Cas, FusionFeature, Observer, Phase, Profile, Result, Selector,
    SnapshotManifest, Store, WriterLease, err, files, noop, sql_error,
};
use kvalah_core::{ErrorCode, Sha256Digest};
use rusqlite::{Connection, Transaction, params};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, mpsc as blocking},
    thread,
};
use tokio::sync::{mpsc, oneshot};

type Operation = Box<dyn FnOnce(&mut Writer) + Send>;
struct Writer {
    profile: WriterLease,
    connections: BTreeMap<Store, Connection>,
    build: String,
    migration_dir: PathBuf,
    observe: Arc<Observer>,
    quiesced: bool,
}

fn open_all(lease: &WriterLease) -> Result<BTreeMap<Store, Connection>> {
    let mut stores = BTreeMap::new();
    for store in Store::ALL {
        let path = Path::new(store.relative_path());
        let mut dir = lease.root().try_clone().map_err(crate::io_error)?;
        for component in path.parent().expect("static store directory").components() {
            dir = files::ensure_dir(
                &dir,
                component
                    .as_os_str()
                    .to_str()
                    .expect("static store directory"),
            )?;
        }
        let database =
            crate::sqlite::connect_writer(&lease.path().join(path), store.wal(), store.timeout())?;
        stores.insert(store, database);
    }
    Ok(stores)
}

pub(crate) fn handoff_closed_node(
    lease: &WriterLease,
    expected: Sha256Digest,
    observe: &Observer,
) -> Result<Selector> {
    // A Node program that lacks the profile lock still owns SQLite locks when
    // connected. Acquire the actual files before changing the authoritative marker.
    let connections = open_all(lease)?;
    let current = crate::backup::watermark(&connections, lease.root())?;
    if current != expected {
        return Err(err(
            ErrorCode::HashMismatch,
            "Node watermark differs from verified state",
        ));
    }
    lease.handoff(Backend::Rust, current, observe)
}

pub(crate) fn closed_node_watermark(lease: &WriterLease) -> Result<Sha256Digest> {
    let connections = open_all(lease)?;
    crate::backup::watermark(&connections, lease.root())
}

#[derive(Clone)]
pub struct Storage {
    sender: mpsc::Sender<Operation>,
}
pub struct Ticket<T>(oneshot::Receiver<Result<T>>);

/// Capacity owned before a compensatable operation starts. Submitting its
/// compensation cannot be delayed or rejected by ordinary queue pressure.
pub struct ReservedTransaction(mpsc::OwnedPermit<Operation>);

impl ReservedTransaction {
    pub fn transaction<T: Send + 'static>(
        self,
        store: Store,
        operation: impl FnOnce(&mut Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Ticket<T> {
        let (command, receipt) = command(transaction_operation(store, |tx, _| operation(tx)));
        self.0.send(command);
        receipt
    }
}

fn command<T: Send + 'static>(
    operation: impl FnOnce(&mut Writer) -> Result<T> + Send + 'static,
) -> (Operation, Ticket<T>) {
    let (sender, receiver) = oneshot::channel();
    let command = Box::new(move |writer: &mut Writer| {
        let result = if writer.quiesced {
            Err(err(ErrorCode::Stale, "writer relinquished the profile"))
        } else {
            writer.profile.verify().and_then(|_| operation(writer))
        };
        let _ = sender.send(result);
    });
    (command, Ticket(receiver))
}

fn queue_error<T>(error: mpsc::error::TrySendError<T>) -> kvalah_core::KvalahError {
    match error {
        mpsc::error::TrySendError::Full(_) => err(ErrorCode::RateLimited, "storage queue full"),
        mpsc::error::TrySendError::Closed(_) => {
            err(ErrorCode::Unavailable, "storage writer stopped")
        }
    }
}

fn transaction_operation<T: Send + 'static>(
    store: Store,
    operation: impl FnOnce(&mut Transaction<'_>, &Observer) -> Result<T> + Send + 'static,
) -> impl FnOnce(&mut Writer) -> Result<T> + Send + 'static {
    move |writer| {
        let observe = &*writer.observe;
        let conn = writer
            .connections
            .get_mut(&store)
            .expect("store established at startup");
        observe(Phase::BeforeTransaction)?;
        let result = crate::write_transaction(conn, store.timeout(), |tx| {
            let result = operation(tx, observe)?;
            observe(Phase::BeforeCommit)?;
            Ok(result)
        })?;
        observe(Phase::AfterCommit)?;
        Ok(result)
    }
}

impl<T> Ticket<T> {
    /// Only for blocking callers. Async Coordinator code uses `resolve`.
    pub fn wait(self) -> Result<T> {
        self.0
            .blocking_recv()
            .map_err(|_| err(ErrorCode::Unavailable, "storage writer stopped"))?
    }
    pub async fn resolve(self) -> Result<T> {
        self.0
            .await
            .map_err(|_| err(ErrorCode::Unavailable, "storage writer stopped"))?
    }
}

#[derive(Serialize)]
pub struct Inspection {
    pub kind: Store,
    pub diagnostics: crate::Diagnostics,
    pub catalog: serde_json::Value,
    pub logical: crate::schema::LogicalDigest,
}

impl Storage {
    pub fn open(profile: Profile, build: &str, queue_capacity: usize) -> Result<Self> {
        Self::open_observed(profile, build, queue_capacity, Arc::new(noop))
    }

    #[cfg(feature = "fault-injection")]
    pub fn open_with_faults(
        profile: Profile,
        build: &str,
        queue_capacity: usize,
        observer: Arc<Observer>,
    ) -> Result<Self> {
        Self::open_observed(profile, build, queue_capacity, observer)
    }

    fn open_observed(
        profile: Profile,
        build: &str,
        queue_capacity: usize,
        observe: Arc<Observer>,
    ) -> Result<Self> {
        if !(1..=4096).contains(&queue_capacity) || build.is_empty() || build.len() > 128 {
            return Err(err(
                ErrorCode::InvalidSchema,
                "invalid storage queue or build identity",
            ));
        }
        let (sender, mut queue) = mpsc::channel::<Operation>(queue_capacity);
        let (startup, ready) = blocking::sync_channel(1);
        let build = build.to_owned();
        thread::Builder::new()
            .name("kvalah-sqlite-writer".into())
            .spawn(move || {
                let initialize = || -> Result<Writer> {
                    let lease = profile.writer(Backend::Rust)?;
                    let mut connections = open_all(&lease)?;
                    files::ensure_dir(lease.root(), "migrations")?;
                    let migration_dir = lease.path().join("migrations");
                    for (store, conn) in &mut connections {
                        crate::schema::migrate(*store, conn, &migration_dir, &build, &*observe)?;
                    }
                    crate::sqlite::write_transaction(
                        connections.get_mut(&Store::Coordinator).expect("opened"),
                        Store::Coordinator.timeout(),
                        |tx| crate::replay::setup(tx),
                    )?;
                    // Existing data is checked after recovering from any interrupted
                    // opening, before the actor reports readiness.
                    for connection in connections.values() {
                        crate::sqlite::require_integrity(connection)?;
                    }
                    Ok(Writer {
                        profile: lease,
                        connections,
                        build,
                        migration_dir,
                        observe,
                        quiesced: false,
                    })
                };
                let mut writer = match initialize() {
                    Ok(writer) => writer,
                    Err(e) => {
                        let _ = startup.send(Err(e));
                        return;
                    }
                };
                if startup.send(Ok(())).is_err() {
                    return;
                }
                while let Some(command) = queue.blocking_recv() {
                    command(&mut writer);
                }
            })
            .map_err(crate::io_error)?;
        ready
            .recv()
            .map_err(|_| err(ErrorCode::Unavailable, "storage writer did not start"))??;
        Ok(Self { sender })
    }

    fn submit<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Writer) -> Result<T> + Send + 'static,
    ) -> Result<Ticket<T>> {
        let (command, receipt) = command(operation);
        self.sender.try_send(command).map_err(queue_error)?;
        Ok(receipt)
    }

    pub fn reserve_transaction(&self) -> Result<ReservedTransaction> {
        self.sender
            .clone()
            .try_reserve_owned()
            .map(ReservedTransaction)
            .map_err(queue_error)
    }

    /// Submit trusted application SQL. Do not put network input in query text.
    pub fn transaction<T: Send + 'static>(
        &self,
        store: Store,
        operation: impl FnOnce(&mut Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<Ticket<T>> {
        self.observed_transaction(store, |tx, _| operation(tx))
    }

    pub(crate) fn observed_transaction<T: Send + 'static>(
        &self,
        store: Store,
        operation: impl FnOnce(&mut Transaction<'_>, &Observer) -> Result<T> + Send + 'static,
    ) -> Result<Ticket<T>> {
        self.submit(transaction_operation(store, operation))
    }

    /// Mutate one database while consulting another on the same fenced writer
    /// turn. The context is read-only, so no cross-database commit is implied.
    pub fn transaction_with_context<T: Send + 'static>(
        &self,
        store: Store,
        context: Store,
        operation: impl FnOnce(&Transaction<'_>, &Connection) -> Result<T> + Send + 'static,
    ) -> Result<Ticket<T>> {
        if store == context {
            return Err(err(
                ErrorCode::InvalidSchema,
                "context must be a separate store",
            ));
        }
        self.submit(move |writer| {
            let observe = &*writer.observe;
            let mut conn = writer.connections.remove(&store).expect("opened store");
            let context = &writer.connections[&context];
            let result = (|| {
                context
                    .pragma_update(None, "query_only", true)
                    .map_err(sql_error)?;
                let result = (|| {
                    observe(Phase::BeforeTransaction)?;
                    let result = crate::write_transaction(&mut conn, store.timeout(), |tx| {
                        let result = operation(tx, context)?;
                        observe(Phase::BeforeCommit)?;
                        Ok(result)
                    })?;
                    observe(Phase::AfterCommit)?;
                    Ok(result)
                })();
                context
                    .pragma_update(None, "query_only", false)
                    .map_err(sql_error)?;
                result
            })();
            writer.connections.insert(store, conn);
            result
        })
    }

    pub fn read<T: Send + 'static>(
        &self,
        store: Store,
        operation: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<Ticket<T>> {
        self.submit(move |writer| {
            let conn = &writer.connections[&store];
            conn.pragma_update(None, "query_only", true)
                .map_err(sql_error)?;
            let result = operation(conn);
            conn.pragma_update(None, "query_only", false)
                .map_err(sql_error)?;
            result
        })
    }

    pub fn inspect(&self, store: Store) -> Result<Ticket<Inspection>> {
        self.read(store, move |conn| {
            Ok(Inspection {
                kind: store,
                diagnostics: crate::diagnostics(conn)?,
                catalog: crate::catalog(conn)?,
                logical: crate::logical_digest(conn)?,
            })
        })
    }

    pub fn activate_fusion(&self, feature: FusionFeature) -> Result<Ticket<()>> {
        self.submit(move |writer| {
            crate::schema::activate(
                writer.connections.get_mut(&Store::Fusion).expect("opened"),
                feature,
                &writer.migration_dir,
                &writer.build,
                &*writer.observe,
            )
        })
    }

    pub fn publish_coordinator(
        &self,
        artifact: Artifact,
        kind: String,
        at: u64,
        input: impl Read + Send + 'static,
    ) -> Result<Ticket<bool>> {
        self.submit(move |writer| {
            if kind.is_empty() || kind.len() > 64 {
                return Err(err(ErrorCode::InvalidSchema, "invalid artifact kind"));
            }
            let cas = coordinator_cas(writer.profile.root())?;
            let new = cas.publish_observed(artifact, input, &*writer.observe)?;
            let conn = writer
                .connections
                .get_mut(&Store::Coordinator)
                .expect("opened");
            (writer.observe)(Phase::BeforeReferenceCommit)?;
            crate::write_transaction(conn, Store::Coordinator.timeout(), |tx| {
                insert_artifact(tx, artifact, &kind, at)
            })?;
            (writer.observe)(Phase::AfterReferenceCommit)?;
            Ok(new)
        })
    }

    /// Open a read capability rooted in the verified laboratory profile.
    pub fn coordinator_cas(&self) -> Result<Ticket<crate::ReadCas>> {
        self.submit(|writer| coordinator_cas(writer.profile.root()).map(crate::ReadCas))
    }

    pub fn fusion_cas(&self) -> Result<Ticket<crate::ReadCas>> {
        self.submit(|writer| fusion_cas(writer.profile.root()).map(crate::ReadCas))
    }

    pub fn fusion_weights(&self) -> Result<Ticket<crate::ReadCas>> {
        self.submit(|writer| fusion_weights(writer.profile.root()).map(crate::ReadCas))
    }

    pub fn publish_fusion_weight(
        &self,
        artifact: Artifact,
        input: impl Read + Send + 'static,
    ) -> Result<Ticket<bool>> {
        self.submit(move |writer| {
            let weights = fusion_weights(writer.profile.root())?;
            weights.reserve_flat(artifact, 16 << 30)?;
            weights.publish_observed(artifact, input, &*writer.observe)
        })
    }

    /// Publish to the legacy-compatible Fusion CAS before committing its SQL reference.
    pub fn publish_fusion(
        &self,
        artifact: Artifact,
        input: impl Read + Send + 'static,
    ) -> Result<Ticket<bool>> {
        self.submit(move |writer| {
            fusion_cas(writer.profile.root())?.publish_observed(artifact, input, &*writer.observe)
        })
    }

    pub fn backup(&self, destination: PathBuf) -> Result<Ticket<SnapshotManifest>> {
        self.submit(move |writer| {
            crate::backup::snapshot(
                &writer.connections,
                writer.profile.root(),
                &destination,
                writer.profile.selector().generation,
                &*writer.observe,
            )
        })
    }

    pub(crate) fn complete_chunks(
        &self,
        id: String,
        device: kvalah_core::DeviceId,
        session: kvalah_core::SessionId,
        now: kvalah_core::Timestamp,
        schema: Option<Vec<kvalah_protocol::tensors::TensorSpec>>,
    ) -> Result<Ticket<Result<Artifact>>> {
        self.submit(move |writer| {
            use crate::chunks::{self, ChunkPlan, ChunkReader};
            let cas = coordinator_cas(writer.profile.root())?;
            let conn = writer
                .connections
                .get_mut(&Store::Coordinator)
                .expect("opened");
            let result = crate::write_transaction(conn, Store::Coordinator.timeout(), |tx| {
                let (artifact, _) = chunks::authorize(tx, &id, &device, &session, now)?;
                let state = chunks::progress(tx, &id, artifact)?;
                if !state.missing.is_empty() {
                    return Err(err(
                        ErrorCode::InvalidTransition,
                        "upload still has missing chunks",
                    ));
                }
                let plan = ChunkPlan {
                    artifact,
                    chunk_bytes: chunks::active(tx, &id, now)?,
                };
                let damaged = chunks::damaged(tx, &id, plan)?;
                if !damaged.is_empty() {
                    for part in damaged {
                        tx.execute(
                            "DELETE FROM upload_chunks WHERE update_id=? AND idx=?",
                            params![id, part],
                        )
                        .map_err(sql_error)?;
                    }
                    return Ok(Err(err(
                        ErrorCode::ChunkRetry,
                        "saved chunk digest differs, request missing chunks",
                    )));
                }
                let release = |tx: &Connection| {
                    tx.execute("DELETE FROM upload_chunks WHERE update_id=?", [&id])
                        .map_err(sql_error)?;
                    tx.execute("DELETE FROM upload_sessions WHERE update_id=?", [&id])
                        .map_err(sql_error)?;
                    Ok(())
                };
                if let Err(e) = cas.publish_observed(
                    artifact,
                    ChunkReader::new(tx, &id, plan),
                    &*writer.observe,
                ) {
                    if e.code != ErrorCode::HashMismatch {
                        return Err(e);
                    }
                    release(tx)?;
                    return Ok(Err(e));
                }
                let mut file = cas.open_verified(artifact)?;
                kvalah_protocol::tensors::verify_file(
                    &mut file,
                    artifact.bytes,
                    kvalah_protocol::tensors::Layout::Legacy,
                    schema.as_deref(),
                )?;
                (writer.observe)(Phase::BeforeReferenceCommit)?;
                insert_artifact(tx, artifact, "update", now.get())?;
                tx.execute(
                    "UPDATE updates SET state='uploaded' WHERE update_id=? AND state='declared'",
                    [&id],
                )
                .map_err(sql_error)?;
                release(tx)?;
                Ok(Ok(artifact))
            })?;
            (writer.observe)(Phase::AfterReferenceCommit)?;
            Ok(result)
        })
    }

    pub fn commit_expert(
        &self,
        update: crate::ExpertCommit,
        input: impl Read + Send + 'static,
    ) -> Result<Ticket<crate::DurableAck>> {
        self.save_expert(update, input, true)
    }

    pub fn accept_expert(
        &self,
        update: crate::ExpertCommit,
        input: impl Read + Send + 'static,
    ) -> Result<Ticket<crate::DurableAck>> {
        self.save_expert(update, input, false)
    }

    fn save_expert(
        &self,
        update: crate::ExpertCommit,
        input: impl Read + Send + 'static,
        commit: bool,
    ) -> Result<Ticket<crate::DurableAck>> {
        self.submit(move |writer| {
            use rusqlite::OptionalExtension;
            let registered = writer.connections[&Store::Coordinator]
                .query_row(
                    "SELECT public_key FROM devices WHERE id=? AND state='active'",
                    [update.device.as_str()],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(sql_error)?;
            if registered.as_deref() != Some(update.public_key.as_str()) {
                return Err(err(
                    ErrorCode::Unauthorized,
                    "receipt key does not belong to an active device",
                ));
            }
            let cas = fusion_cas(writer.profile.root())?;
            update.verify_receipt()?;
            cas.publish_observed(update.candidate, input, &*writer.observe)?;
            let mut file = cas.open_verified(update.candidate)?;
            update.verify_tensors(&mut file)?;
            let conn = writer.connections.get_mut(&Store::Fusion).expect("opened");
            (writer.observe)(Phase::BeforeTransaction)?;
            (writer.observe)(Phase::BeforeReferenceCommit)?;
            let ack = crate::write_transaction(conn, Store::Fusion.timeout(), |tx| {
                let ack = if commit {
                    update.commit(tx)?
                } else {
                    update.accept(tx)?
                };
                (writer.observe)(Phase::AfterInsert)?;
                (writer.observe)(Phase::BeforeCommit)?;
                Ok(ack)
            })?;
            (writer.observe)(Phase::AfterCommit)?;
            (writer.observe)(Phase::AfterReferenceCommit)?;
            (writer.observe)(Phase::BeforeDurableAck)?;
            (writer.observe)(Phase::AfterDurableAck)?;
            Ok(ack)
        })
    }

    pub fn watermark(&self) -> Result<Ticket<Sha256Digest>> {
        self.submit(|writer| crate::backup::watermark(&writer.connections, writer.profile.root()))
    }

    pub fn checkpoint(&self, store: Store) -> Result<Ticket<[i64; 3]>> {
        self.submit(move |writer| {
            writer.connections[&store]
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                    Ok([r.get(0)?, r.get(1)?, r.get(2)?])
                })
                .map_err(sql_error)
        })
    }

    pub fn close(&self) -> Result<Ticket<()>> {
        self.submit(|writer| {
            writer.connections.clear();
            writer.quiesced = true;
            writer.profile.release();
            Ok(())
        })
    }

    /// Use the latest verified snapshot's watermark, after durable ACKs are
    /// reconciled. An earlier snapshot cannot authorize handing the profile back.
    pub fn handoff_to_node(&self, expected: Sha256Digest) -> Result<Ticket<Selector>> {
        self.submit(move |writer| {
            for conn in writer.connections.values() {
                crate::sqlite::require_integrity(conn)?;
            }
            let current = crate::backup::watermark(&writer.connections, writer.profile.root())?;
            if current != expected {
                return Err(err(
                    ErrorCode::Stale,
                    "rollback watermark is no longer current",
                ));
            }
            (writer.observe)(Phase::DuringRollback)?;
            let result = writer
                .profile
                .handoff(Backend::Node, current, &*writer.observe);
            if result.is_ok() || writer.profile.verify().is_err() {
                writer.connections.clear();
                writer.quiesced = true;
                writer.profile.release();
            }
            result
        })
    }
}

pub(crate) fn coordinator_cas(root: &cap_std::fs::Dir) -> Result<Cas> {
    Cas::from_dir(files::ensure_dir(
        &files::ensure_dir(root, "coordinator")?,
        "cas",
    )?)
}

fn fusion_cas(root: &cap_std::fs::Dir) -> Result<Cas> {
    let fusion = files::ensure_dir(root, "fusion")?;
    Cas::from_dir(files::ensure_dir(&fusion, "artifacts")?)
}

fn fusion_weights(root: &cap_std::fs::Dir) -> Result<Cas> {
    let fusion = files::ensure_dir(root, "fusion")?;
    Cas::from_flat_dir(files::ensure_dir(&fusion, "weights")?)
}

pub(crate) fn insert_artifact(
    conn: &Connection,
    item: Artifact,
    kind: &str,
    at: u64,
) -> Result<()> {
    let hash = item.sha256.to_string();
    conn.execute(
        "INSERT OR IGNORE INTO artifacts(sha256,kind,bytes,created_at) VALUES(?,?,?,?)",
        params![hash, kind, item.bytes, at],
    )
    .map_err(sql_error)?;
    let previous: u64 = conn
        .query_row("SELECT bytes FROM artifacts WHERE sha256=?", [hash], |r| {
            r.get(0)
        })
        .map_err(sql_error)?;
    if previous != item.bytes {
        return Err(err(ErrorCode::HashMismatch, "stored CAS reference differs"));
    }
    Ok(())
}
