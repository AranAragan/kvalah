mod actor;
mod backup;
mod cas;
mod chunks;
pub mod delivery;
pub mod desktop_inventory;
mod directory;
mod fence;
mod files;
mod outbox;
mod replay;
mod schema;
mod sqlite;
mod stream_store;
#[cfg(test)]
mod tests;
mod traffic;

pub use actor::{ReservedTransaction, Storage, Ticket};
pub use backup::{
    SnapshotManifest, SnapshotMember, parse_manifest, restore_snapshot, verify_snapshot,
};
pub use cas::{Artifact, Cas, Reachability, ReadCas};
pub use chunks::{ChunkPart, ChunkPlan, ChunkProgress, Chunks};
pub use directory::Directory;
pub use fence::{Backend, Profile, Selector, WriterLease};
pub use outbox::{
    Cursor, DeliveryState, DurableAck, EvaluationRecovery, EvaluationReservation, ExpertCommit,
    FileOutbox, OutboxEntry, ReceiptState, StepOutbox,
};
pub use replay::{PersistentReplay, ReplayContext};
pub use schema::{FusionFeature, Migration, Store, catalog, logical_digest};
pub use sqlite::{Diagnostics, ReadOnly, diagnostics, write_transaction};
pub use stream_store::{StreamEvent, StreamLayout, StreamReceipt, StreamStore, StreamTimings};
pub use traffic::{
    TrafficCharge, account_traffic, begin_storage_get, recover_storage_gets, refund_storage_get,
    refund_unsent_traffic, reserve_storage_get,
};

use kvalah_core::{ErrorCode, KvalahError};
pub type Result<T> = kvalah_core::Result<T>;

fn err(code: ErrorCode, text: &'static str) -> KvalahError {
    KvalahError::new(code, text)
}

/// Translate SQLite errors without exposing SQL statements, paths or values.
pub fn sql_error(e: rusqlite::Error) -> KvalahError {
    use rusqlite::ErrorCode as Sql;
    let code = match e.sqlite_error_code() {
        Some(Sql::DiskFull) => ErrorCode::DiskSpace,
        Some(Sql::ConstraintViolation) => ErrorCode::Conflict,
        Some(Sql::DatabaseCorrupt | Sql::NotADatabase) => ErrorCode::HashMismatch,
        Some(Sql::TooBig) => ErrorCode::TooLarge,
        Some(_) => ErrorCode::Unavailable,
        None if matches!(e, rusqlite::Error::QueryReturnedNoRows) => ErrorCode::NotFound,
        None => ErrorCode::InvalidSchema,
    };
    let detail = e.sqlite_error().map(|cause| cause.extended_code);
    KvalahError::new(
        code,
        format!("SQLite operation failed, extended code {detail:?}"),
    )
}

fn io_error(e: std::io::Error) -> KvalahError {
    use std::io::ErrorKind as Io;
    let code = match e.kind() {
        Io::NotFound => ErrorCode::NotFound,
        Io::AlreadyExists => ErrorCode::Conflict,
        Io::StorageFull => ErrorCode::DiskSpace,
        Io::InvalidInput | Io::InvalidData => ErrorCode::InvalidSchema,
        _ => ErrorCode::Unavailable,
    };
    KvalahError::new(
        code,
        format!(
            "filesystem operation failed, kind {:?}, OS code {:?}",
            e.kind(),
            e.raw_os_error()
        ),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    BeforeTransaction,
    AfterInsert,
    BeforeCommit,
    AfterCommit,
    BeforeFileSync,
    AfterFileSync,
    BeforePublication,
    AfterPublication,
    BeforeReferenceCommit,
    AfterReferenceCommit,
    BeforeDurableAck,
    AfterDurableAck,
    BeforeWriterMarker,
    AfterWriterMarker,
    DuringBackup,
    DuringMigration,
    DuringRollback,
}

/// Explicit observer for laboratory fault injection. Production defaults are no-op.
pub type Observer = dyn Fn(Phase) -> Result<()> + Send + Sync;
fn noop(_: Phase) -> Result<()> {
    Ok(())
}
