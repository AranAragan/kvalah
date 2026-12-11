use crate::{Artifact, Result, err, files, io_error, sql_error};
use cap_std::fs::Dir;
use kvalah_core::{AssignmentId, DeviceId, ErrorCode, ExpertId, Sha256Digest, Timestamp};
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::sha256,
    tensors::{Layout, TensorSpec, verify_file},
};
use kvalah_security::{EnvelopeKind, PublicIdentity, verify_envelope};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{
    Value,
    value::{RawValue, to_raw_value},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::Path,
};

mod evaluation_reservation;
pub use evaluation_reservation::{EvaluationRecovery, EvaluationReservation};

const MAX_PENDING: usize = 4096;
const MAX_TOTAL_ENTRIES: usize = 2 * MAX_PENDING;
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const RETAINED: &str = "retained";
const MAX_ENTRY: u64 = 1024 * 1024;
const STEP_BATCH: usize = 32;
const METRICS: [&str; 11] = [
    "compute_ms",
    "download_ms",
    "wall_ms",
    "model_load_ms",
    "peak_allocated_bytes",
    "peak_reserved_bytes",
    "mlx_peak_bytes",
    "physical_footprint_bytes",
    "grad_norm_before_clip",
    "grad_norm_after_clip",
    "optimizer_state_bytes",
];

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptState {
    Accepted,
    Committed,
}

#[derive(Debug, Clone, Serialize)]
pub struct DurableAck {
    assignment: AssignmentId,
    sha256: Sha256Digest,
    receipt_sha256: Sha256Digest,
    status: ReceiptState,
}

impl DurableAck {
    pub fn status(&self) -> ReceiptState {
        self.status
    }
    pub fn receipt_digest(&self) -> Sha256Digest {
        self.receipt_sha256
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct Task {
    task_id: String,
    lease_id: String,
}

#[derive(Debug, Deserialize)]
pub struct OutboxEntry {
    pub key: Sha256Digest,
    task: Task,
    pub payload_sha256: Sha256Digest,
    pub bytes: u64,
    pub state: String,
    pub created_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Declared,
    Uploaded,
    AwaitingAck,
    Accepted,
    Committed,
    Rejected,
    Quarantined,
    Expired,
}

impl OutboxEntry {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() as u64 > MAX_ENTRY {
            return Err(err(ErrorCode::TooLarge, "outbox metadata too large"));
        }
        let parsed: Self = serde_json::from_slice(bytes)
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid outbox metadata"))?;
        if parsed.task.task_id.len() > 128
            || parsed.task.task_id.is_empty()
            || parsed.task.lease_id.len() > 128
            || parsed.task.lease_id.is_empty()
            || parsed.task.task_id.contains('|')
            || parsed.task.lease_id.contains('|')
            || parsed.state.len() > 64
            || parsed.bytes > 32 * 1024 * 1024 * 1024
            || parsed.key
                != sha256(
                    format!(
                        "kc2-update|{}|{}|{}",
                        parsed.task.task_id, parsed.task.lease_id, parsed.payload_sha256
                    )
                    .as_bytes(),
                )
        {
            return Err(err(
                ErrorCode::InvalidSchema,
                "outbox metadata identity mismatch",
            ));
        }
        Ok(parsed)
    }
}

pub struct FileOutbox {
    root: Dir,
}

impl FileOutbox {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            root: files::root(path)?,
        })
    }

    fn raw(&self, key: Sha256Digest) -> Result<(Dir, OutboxEntry, Vec<u8>)> {
        let name = key.to_string();
        let dir = match files::subdir(&self.root, Path::new(&name)) {
            Err(error) if error.code == ErrorCode::NotFound => {
                let retained = files::subdir(&self.root, Path::new(RETAINED))?;
                let prefix = files::subdir(&retained, Path::new(&name[..2]))?;
                files::subdir(&prefix, Path::new(&name))?
            }
            value => value?,
        };
        for name in ["meta.json", "previous.json"] {
            if let Ok(bytes) = files::read_bounded(&dir, name, MAX_ENTRY)
                && let Ok(entry) = OutboxEntry::parse(&bytes)
                && entry.key == key
            {
                return Ok((dir, entry, bytes));
            }
        }
        Err(err(
            ErrorCode::HashMismatch,
            "neither outbox metadata generation verified",
        ))
    }

    pub fn pending(&self) -> Result<Vec<OutboxEntry>> {
        self.entries(|state| !terminal(state))
    }

    pub fn recoverable(&self) -> Result<Vec<OutboxEntry>> {
        self.entries(|state| {
            !terminal(state) || matches!(state, "accepted" | "acked" | "awaiting_ack")
        })
    }

    fn entries(&self, include: impl Fn(&str) -> bool) -> Result<Vec<OutboxEntry>> {
        let mut result = Vec::new();
        let mut entries = 0;
        for item in self.root.entries().map_err(io_error)? {
            let name = item.map_err(io_error)?.file_name();
            if name == RETAINED || name == "publication.lock" {
                continue;
            }
            entries += 1;
            if entries > MAX_PENDING {
                return Err(err(ErrorCode::TooLarge, "outbox limit exceeded"));
            }
            let Some(key) = name.to_str().and_then(|s| s.parse().ok()) else {
                continue;
            };
            let (_, entry, _) = self.raw(key)?;
            if include(&entry.state) {
                result.push(entry);
            }
        }
        result.sort_by_key(|v| (v.created_at, v.key.to_string()));
        Ok(result)
    }

    pub fn record(&self, key: Sha256Digest) -> Result<Vec<u8>> {
        Ok(self.raw(key)?.2)
    }

    pub fn put(&self, metadata: &[u8], mut payload: impl Read) -> Result<OutboxEntry> {
        let entry = OutboxEntry::parse(metadata)?;
        if entry.state != "pending" {
            return Err(err(
                ErrorCode::InvalidTransition,
                "new outbox entry must be pending",
            ));
        }
        let _lock = self.publication_lock()?;
        let name = entry.key.to_string();
        match self.raw(entry.key) {
            Ok((_, prior, _)) => {
                self.bytes(entry.key)?;
                return Ok(prior);
            }
            Err(e) if e.code == ErrorCode::NotFound => {}
            Err(e) => return Err(e),
        }
        self.ensure_publication_capacity(entry.bytes)?;
        // Publish a complete directory, not a digest path visible before its
        // metadata. A killed writer can leave only an unreferenced stage.
        let stage = files::random_name("outbox-stage")?;
        let dir = files::ensure_dir(&self.root, &stage)?;
        let result = (|| {
            let mut file = files::create_file(&dir, "update.safetensors")?;
            let (sha256, bytes) = files::stream(&mut payload, &mut file, entry.bytes)?;
            if (sha256, bytes) != (entry.payload_sha256, entry.bytes) {
                return Err(err(ErrorCode::HashMismatch, "outbox supplied bytes differ"));
            }
            file.sync_all().map_err(io_error)?;
            drop(file);
            files::replace(&dir, "previous.json", metadata)?;
            files::replace(&dir, "meta.json", metadata)
        })();
        drop(dir);
        let result = result.and_then(|()| match self.root.rename(&stage, &self.root, &name) {
            Ok(()) => {
                files::sync_directory(&self.root)?;
                Ok(entry)
            }
            Err(_) if self.root.symlink_metadata(&name).is_ok() => {
                let (_, prior, _) = self.raw(entry.key)?;
                self.bytes(entry.key)?;
                Ok(prior)
            }
            Err(rename) => Err(io_error(rename)),
        });
        if let Ok(dir) = files::subdir(&self.root, Path::new(&stage)) {
            for member in ["meta.json", "previous.json", "update.safetensors"] {
                let _ = dir.remove_file(member);
            }
            drop(dir);
            let _ = self.root.remove_dir(&stage);
        }
        result
    }

    fn publication_lock(&self) -> Result<File> {
        let lock = match files::create_file(&self.root, "publication.lock") {
            Err(error) if error.code == ErrorCode::Conflict => {
                files::regular(&self.root, "publication.lock")
            }
            result => result,
        }?;
        lock.try_lock()
            .map_err(|_| err(ErrorCode::Conflict, "outbox publication is busy"))?;
        Ok(lock)
    }

    fn ensure_publication_capacity(&self, new_payload: u64) -> Result<()> {
        let mut count = 0;
        let mut bytes = entry_budget(new_payload);
        let mut candidate = None;
        for item in self.root.entries().map_err(io_error)? {
            let file_name = item.map_err(io_error)?.file_name();
            if file_name == RETAINED || file_name == "publication.lock" {
                continue;
            }
            count += 1;
            if count > MAX_PENDING {
                return Err(err(ErrorCode::TooLarge, "outbox limit exceeded"));
            }
            bytes = bytes.saturating_add(directory_budget(&self.root, &file_name)?);
        }
        let mut total = count;
        match files::subdir(&self.root, Path::new(RETAINED)) {
            Ok(retained) => {
                for prefix in retained.entries().map_err(io_error)? {
                    let name = prefix.map_err(io_error)?.file_name();
                    if !name
                        .to_str()
                        .is_some_and(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    {
                        return Err(err(
                            ErrorCode::HashMismatch,
                            "invalid retained outbox directory",
                        ));
                    }
                    let bucket = files::subdir(&retained, Path::new(&name))?;
                    for dir in bucket.entries().map_err(io_error)? {
                        let dir = dir.map_err(io_error)?.file_name();
                        total += 1;
                        bytes = bytes.saturating_add(directory_budget(&bucket, &dir)?);
                        if total >= MAX_TOTAL_ENTRIES || bytes > MAX_TOTAL_BYTES {
                            return Err(retained_pressure());
                        }
                    }
                }
            }
            Err(error) if error.code == ErrorCode::NotFound => {}
            Err(error) => return Err(error),
        }
        if total >= MAX_TOTAL_ENTRIES || bytes > MAX_TOTAL_BYTES {
            return Err(retained_pressure());
        }
        if count < MAX_PENDING {
            return Ok(());
        }
        for item in self.root.entries().map_err(io_error)? {
            let file_name = item.map_err(io_error)?.file_name();
            if let Some(key) = file_name.to_str().and_then(|s| s.parse().ok())
                && matches!(
                    self.raw(key)?.1.state.as_str(),
                    "committed" | "rejected" | "cancelled" | "expired" | "restart_required"
                )
            {
                candidate = Some(key);
                break;
            }
        }
        let key = candidate
            .ok_or_else(|| err(ErrorCode::RateLimited, "durable outbox capacity reached"))?;
        // Finalized entries can no longer be delivered. Keep the original
        // directory, payload and key lookup for audit and idempotency.
        let name = key.to_string();
        self.bytes(key)?;
        let retained = files::ensure_dir(&self.root, RETAINED)?;
        let prefix = files::ensure_dir(&retained, &name[..2])?;
        self.root.rename(&name, &prefix, &name).map_err(io_error)?;
        files::sync_directory(&prefix)?;
        files::sync_directory(&self.root)
    }

    pub fn bytes(&self, key: Sha256Digest) -> Result<File> {
        let (dir, entry, _) = self.raw(key)?;
        let mut file = files::regular(&dir, "update.safetensors")?;
        crate::cas::verify(
            &mut file,
            Artifact {
                sha256: entry.payload_sha256,
                bytes: entry.bytes,
            },
        )?;
        Ok(file)
    }

    /// Legacy v2 status comes over pinned HTTPS. It must name the same task
    /// and payload before it can advance this journal. Fusion acknowledgements
    /// use the separately verified signed receipt path.
    pub fn note_delivery(
        &self,
        key: Sha256Digest,
        state: DeliveryState,
        status: Option<&Value>,
        at: Timestamp,
    ) -> Result<()> {
        let (dir, entry, original) = self.raw(key)?;
        let mut fields: BTreeMap<String, Box<RawValue>> = serde_json::from_slice(&original)
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid delivery record"))?;
        use DeliveryState::*;
        if entry.state == "committed"
            || matches!(entry.state.as_str(), "accepted" | "acked")
                && !matches!(state, Accepted | Committed)
            || matches!(
                entry.state.as_str(),
                "rejected" | "quarantined" | "expired" | "cancelled" | "restart_required"
            )
        {
            return Ok(());
        }
        if let Some(status) = status {
            let update = status["update_id"]
                .as_str()
                .filter(|value| {
                    value.len() <= 128
                        && value.starts_with("upd-")
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                })
                .ok_or_else(|| err(ErrorCode::InvalidSchema, "invalid update ID"))?;
            if status["task_id"].as_str() != Some(entry.task.task_id.as_str())
                || status["payload_sha256"].as_str()
                    != Some(entry.payload_sha256.to_string().as_str())
                || fields.get("update_id").is_some_and(|v| {
                    serde_json::from_str::<String>(v.get()).ok().as_deref() != Some(update)
                })
            {
                return Err(err(
                    ErrorCode::HashMismatch,
                    "delivery status differs from the saved update",
                ));
            }
            if state == Committed
                && (status["state"] != "accepted" || status["round_state"] != "COMMITTED")
            {
                return Err(err(
                    ErrorCode::InvalidTransition,
                    "legacy status has no commit",
                ));
            }
            let wire = match state {
                Declared => "declared",
                Uploaded => "uploaded",
                Accepted | Committed => "accepted",
                Rejected => "rejected",
                Quarantined => "quarantined",
                _ => {
                    return Err(err(
                        ErrorCode::InvalidTransition,
                        "unexpected remote delivery state",
                    ));
                }
            };
            if status["state"] != wire {
                return Err(err(
                    ErrorCode::InvalidTransition,
                    "legacy update state differs from status",
                ));
            }
            fields.insert(
                "update_id".into(),
                to_raw_value(update).map_err(delivery_serialization)?,
            );
            fields.insert(
                "result".into(),
                to_raw_value(status).map_err(delivery_serialization)?,
            );
        } else if !matches!(state, AwaitingAck | Expired) {
            return Err(err(
                ErrorCode::InvalidTransition,
                "delivery state requires remote status",
            ));
        }
        fields.insert(
            "state".into(),
            to_raw_value(&state).map_err(delivery_serialization)?,
        );
        fields.insert(
            "closed_at".into(),
            to_raw_value(&at.get()).map_err(delivery_serialization)?,
        );
        let next = serde_json::to_vec(&fields).map_err(delivery_serialization)?;
        files::replace(&dir, "previous.json", &original)?;
        files::replace(&dir, "meta.json", &next)
    }

    /// Keep the original signed substrings and the exact payload. A committed
    /// entry never regresses to accepted when an old acknowledgement arrives.
    pub fn acknowledge(
        &self,
        key: Sha256Digest,
        ack: &DurableAck,
        at: Timestamp,
    ) -> Result<ReceiptState> {
        let (dir, entry, original) = self.raw(key)?;
        if entry.task.task_id != ack.assignment.as_str() || entry.payload_sha256 != ack.sha256 {
            return Err(err(
                ErrorCode::HashMismatch,
                "receipt differs from the outbox entry",
            ));
        }
        self.bytes(key)?;
        if entry.state == "committed" {
            return Ok(ReceiptState::Committed);
        }
        let mut value: BTreeMap<String, Box<RawValue>> = serde_json::from_slice(&original)
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid outbox fields"))?;
        let serialize_error = |_| {
            err(
                ErrorCode::Internal,
                "could not encode durable acknowledgement",
            )
        };
        value.insert(
            "state".into(),
            to_raw_value(&ack.status).map_err(serialize_error)?,
        );
        value.insert("result".into(), to_raw_value(ack).map_err(serialize_error)?);
        value.insert(
            "closed_at".into(),
            to_raw_value(&at.get()).map_err(serialize_error)?,
        );
        let next = serde_json::to_vec(&value).map_err(serialize_error)?;
        files::replace(&dir, "previous.json", &original)?;
        files::replace(&dir, "meta.json", &next)?;
        Ok(ack.status)
    }

    /// Confirm an authenticated Fusion status only for this exact scoped assignment and payload.
    pub fn acknowledge_training(
        &self,
        key: Sha256Digest,
        reply: &Value,
        at: Timestamp,
    ) -> Result<ReceiptState> {
        let (_, entry, raw) = self.raw(key)?;
        let record: Value = serde_json::from_slice(&raw)
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid training outbox"))?;
        let id: AssignmentId = entry.task.task_id.parse()?;
        let receipt = &record["receipt"];
        let signed: Sha256Digest = record["receipt_sha256"]
            .as_str()
            .ok_or_else(|| err(ErrorCode::InvalidSchema, "missing receipt digest"))?
            .parse()?;
        let bytes = serde_json::to_vec(receipt).map_err(delivery_serialization)?;
        let digest = sha256(&canonical_json(&bytes, Limits::default())?);
        let status = match reply["status"].as_str() {
            Some("accepted") => ReceiptState::Accepted,
            Some("committed")
                if serde_json::from_value::<Sha256Digest>(reply["checkpoint"].clone()).is_ok() =>
            {
                ReceiptState::Committed
            }
            _ => {
                return Err(err(
                    ErrorCode::InvalidTransition,
                    "Fusion acknowledgement is incomplete",
                ));
            }
        };
        if record["scope"] != "fusion-training"
            || digest != signed
            || reply["id"] != id.as_str()
            || receipt["record"]["assignment_id"] != id.as_str()
            || receipt["record"]["update_sha256"] != entry.payload_sha256.to_string()
            || reply["sha256"] != entry.payload_sha256.to_string()
            || reply
                .get("receipt_sha256")
                .is_some_and(|h| h != &signed.to_string())
        {
            return Err(err(
                ErrorCode::HashMismatch,
                "Fusion acknowledgement differs from journal",
            ));
        }
        self.acknowledge(
            key,
            &DurableAck {
                assignment: id,
                sha256: entry.payload_sha256,
                receipt_sha256: signed,
                status,
            },
            at,
        )
    }

    /// A pinned Coordinator confirms the original signed evaluation envelope,
    /// whose canonical bytes are the payload of this separately scoped journal.
    pub fn acknowledge_evaluation(
        &self,
        key: Sha256Digest,
        response: &Value,
        at: Timestamp,
    ) -> Result<ReceiptState> {
        let (_, entry, metadata) = self.raw(key)?;
        let saved: Value = serde_json::from_slice(&metadata)
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid evaluation journal"))?;
        if saved["scope"] != "fusion-evaluation"
            || !saved["evaluation_id"].is_string()
            || saved["evaluation_id"] != response["evaluation_id"]
            || response["status"] != "COMPLETE"
            || response["assignment_id"] != entry.task.task_id
            || response["receipt_sha256"] != entry.payload_sha256.to_string()
        {
            return Err(err(
                ErrorCode::DuplicateDifferent,
                "evaluation acknowledgement differs from the saved receipt",
            ));
        }
        let ack = DurableAck {
            assignment: entry.task.task_id.parse()?,
            sha256: entry.payload_sha256,
            receipt_sha256: entry.payload_sha256,
            status: ReceiptState::Committed,
        };
        self.acknowledge(key, &ack, at)
    }

    /// Record an authenticated terminal response while retaining the original receipt.
    pub fn retire_evaluation(
        &self,
        key: Sha256Digest,
        response: &Value,
        at: Timestamp,
    ) -> Result<()> {
        let (dir, entry, original) = self.raw(key)?;
        let saved: Value = serde_json::from_slice(&original)
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid evaluation journal"))?;
        let state = match response["status"].as_str() {
            Some("EXPIRED") => "expired",
            Some("CANCELLED") => "cancelled",
            Some("RESTART_REQUIRED")
                if response["retirement"]["manifest"]["kind"] == "evaluation-retirement/v1"
                    && response["retirement"]["manifest"]["assignment_id"]
                        == entry.task.task_id
                    && response["retirement"]["manifest"]["evaluation_id"]
                        == saved["evaluation_id"] =>
            {
                "restart_required"
            }
            _ => {
                return Err(err(
                    ErrorCode::InvalidTransition,
                    "evaluation is still live",
                ));
            }
        };
        if saved["scope"] != "fusion-evaluation"
            || entry.task.lease_id != entry.task.task_id
            || !saved["evaluation_id"].is_string()
            || saved["evaluation_id"] != response["evaluation_id"]
            || response["assignment_id"] != entry.task.task_id
            || !response["receipt_sha256"].is_null()
        {
            return Err(err(
                ErrorCode::DuplicateDifferent,
                "terminal status differs from the saved evaluation",
            ));
        }
        if terminal(&entry.state) {
            return Ok(());
        }
        self.bytes(key)?;
        let mut fields: BTreeMap<String, Box<RawValue>> = serde_json::from_slice(&original)
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid outbox fields"))?;
        fields.insert(
            "state".into(),
            to_raw_value(state).map_err(delivery_serialization)?,
        );
        fields.insert(
            "result".into(),
            to_raw_value(response).map_err(delivery_serialization)?,
        );
        fields.insert(
            "closed_at".into(),
            to_raw_value(&at.get()).map_err(delivery_serialization)?,
        );
        let next = serde_json::to_vec(&fields).map_err(delivery_serialization)?;
        files::replace(&dir, "previous.json", &original)?;
        files::replace(&dir, "meta.json", &next)
    }
}

fn delivery_serialization(_: serde_json::Error) -> kvalah_core::KvalahError {
    err(
        ErrorCode::Internal,
        "could not encode legacy delivery state",
    )
}

fn retained_pressure() -> kvalah_core::KvalahError {
    err(
        ErrorCode::DiskSpace,
        "active and retained outbox storage budget reached",
    )
}

fn entry_budget(payload: u64) -> u64 {
    // Hold space for both metadata generations even as their status changes.
    payload.saturating_add(2 * MAX_ENTRY)
}

fn directory_budget(dir: &Dir, name: &std::ffi::OsStr) -> Result<u64> {
    let entry = files::subdir(dir, Path::new(name))?;
    let payload = match entry.symlink_metadata("update.safetensors") {
        Ok(meta) if meta.is_file() => meta.len(),
        Ok(_) => return Err(err(ErrorCode::HashMismatch, "invalid outbox payload")),
        // A publication interrupted before writing its payload still occupies
        // an active slot. It is never erased as a side effect of admission.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(io_error(error)),
    };
    let journal = match entry.symlink_metadata(evaluation_reservation::SEAL) {
        Ok(meta) if meta.is_file() => meta.len(),
        Ok(_) => return Err(err(ErrorCode::HashMismatch, "invalid evaluation journal")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(io_error(error)),
    };
    Ok(entry_budget(payload.saturating_add(journal)))
}

fn terminal(s: &str) -> bool {
    matches!(
        s,
        "acked"
            | "accepted"
            | "committed"
            | "awaiting_ack"
            | "rejected"
            | "abandoned"
            | "expired"
            | "quarantined"
            | "corrupt"
            | "cancelled"
            | "restart_required"
    )
}

pub struct StepOutbox;
impl StepOutbox {
    pub fn add(tx: &Transaction<'_>, id: &AssignmentId, step: &Value) -> Result<bool> {
        let (index, record) = step_record(step)?;
        let previous = tx
            .query_row(
                "SELECT record FROM steps WHERE assignment=? AND step=?",
                params![id.as_str(), index],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(sql_error)?;
        if let Some(previous) = previous {
            if previous != record {
                return Err(err(ErrorCode::DuplicateDifferent, "saved step differs"));
            }
            return Ok(true);
        }
        if tx
            .query_row("SELECT count(*) FROM steps", [], |r| r.get::<_, usize>(0))
            .map_err(sql_error)?
            >= MAX_PENDING
        {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO steps VALUES(?,?,?)",
            params![id.as_str(), index, record],
        )
        .map_err(sql_error)?;
        Ok(true)
    }

    pub fn batch(conn: &rusqlite::Connection, id: &AssignmentId) -> Result<Vec<String>> {
        let mut stmt = conn
            .prepare("SELECT record FROM steps WHERE assignment=? ORDER BY step LIMIT ?")
            .map_err(sql_error)?;
        stmt.query_map(params![id.as_str(), STEP_BATCH], |r| r.get(0))
            .map_err(sql_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql_error)
    }

    /// `committed` comes from the authenticated receiver's durable reply.
    /// Recheck each sent record so an old ACK cannot delete a changed step.
    pub fn ack(
        tx: &Transaction<'_>,
        id: &AssignmentId,
        sent: &[String],
        committed: &[u64],
    ) -> Result<usize> {
        if committed.len() > STEP_BATCH || sent.len() > STEP_BATCH {
            return Err(err(ErrorCode::TooLarge, "step ACK exceeds batch"));
        }
        let acknowledged: BTreeSet<_> = committed.iter().copied().collect();
        let mut removed = 0;
        for record in sent {
            let step: Value = serde_json::from_str(record)
                .map_err(|_| err(ErrorCode::InvalidSchema, "step record invalid"))?;
            let (idx, canonical) = step_record(&step)?;
            if acknowledged.contains(&idx) {
                removed += tx
                    .execute(
                        "DELETE FROM steps WHERE assignment=? AND step=? AND record=?",
                        params![id.as_str(), idx, canonical],
                    )
                    .map_err(sql_error)?;
            }
        }
        Ok(removed)
    }
}

fn step_record(value: &Value) -> Result<(u64, String)> {
    let good_n = |key: &str| {
        value[key]
            .as_u64()
            .filter(|n| (1..=kvalah_core::MAX_SAFE_INTEGER).contains(n))
    };
    let step =
        good_n("step").ok_or_else(|| err(ErrorCode::InvalidSchema, "invalid step number"))?;
    if good_n("supervised_tokens").is_none()
        || !value["loss"]
            .as_f64()
            .is_some_and(|n| n.is_finite() && n >= 0.0)
    {
        return Err(err(ErrorCode::InvalidSchema, "invalid step observation"));
    }
    let mut out = serde_json::json!({"step":step,"loss":value["loss"],"supervised_tokens":value["supervised_tokens"]});
    for key in METRICS {
        if value[key]
            .as_f64()
            .is_some_and(|n| (0.0..=kvalah_core::MAX_SAFE_INTEGER as f64).contains(&n))
        {
            out[key] = value[key].clone();
        }
    }
    let bytes = serde_json::to_vec(&out)
        .map_err(|_| err(ErrorCode::InvalidSchema, "invalid step value"))?;
    let record = canonical_json(&bytes, Limits::default())?;
    Ok((
        step,
        String::from_utf8(record).expect("canonical JSON is UTF-8"),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub epoch: u64,
    pub index: u64,
}

/// A local integration supplies this operation only after validating a
/// completed expert result and approving the checkpoint decision.
pub struct ExpertCommit {
    pub expert: ExpertId,
    pub assignment: AssignmentId,
    pub device: DeviceId,
    pub parent: Sha256Digest,
    pub frozen: Sha256Digest,
    pub candidate: Artifact,
    pub predecessor: Cursor,
    pub accepted: Cursor,
    pub tokens: u64,
    pub steps: u64,
    pub at: Timestamp,
    pub envelope: String,
    pub public_key: String,
    pub schema: Vec<TensorSpec>,
}

impl ExpertCommit {
    pub(crate) fn verify_receipt(&self) -> Result<()> {
        let public_key = PublicIdentity::from_spki_b64(&self.public_key)?;
        let proof = verify_envelope(self.envelope.as_bytes(), &public_key)?;
        if proof.kind() != &EnvelopeKind::Record {
            return Err(err(ErrorCode::ForbiddenScope, "worker record required"));
        }
        let v: Value = serde_json::from_slice(proof.canonical_payload())
            .map_err(|_| err(ErrorCode::InvalidSchema, "worker record malformed"))?;
        if v["format"] != "kvalah-fusion-training-receipt/1"
            || v["status"] != "UPDATE_READY"
            || v["assignment_id"] != self.assignment.as_str()
            || v["device_id"] != self.device.as_str()
            || v["parent_sha256"] != self.parent.to_string()
            || v["update_sha256"] != self.candidate.sha256.to_string()
            || v["steps"] != self.steps
            || v["supervised_tokens"] != self.tokens
            || v["frozen_unchanged"] != true
            || self.tokens == 0
            || self.steps == 0
            || (self.accepted.epoch, self.accepted.index)
                <= (self.predecessor.epoch, self.predecessor.index)
        {
            return Err(err(
                ErrorCode::InvalidSchema,
                "worker record does not bind the checkpoint",
            ));
        }
        Ok(())
    }
    pub(crate) fn verify_tensors(&self, file: &mut File) -> Result<()> {
        let verified = verify_file(
            file,
            self.candidate.bytes,
            Layout::Fusion,
            Some(&self.schema),
        )?;
        if verified.frozen != self.frozen {
            return Err(err(
                ErrorCode::FrozenAChanged,
                "checkpoint changed Frozen A",
            ));
        }
        if verified.sha256 != self.candidate.sha256 {
            return Err(err(ErrorCode::HashMismatch, "checkpoint bytes changed"));
        }
        Ok(())
    }
    fn receipt(&self, tx: &Transaction<'_>, status: ReceiptState) -> Result<DurableAck> {
        let digest = kvalah_protocol::hash::hash_json(self.envelope.as_bytes(), Limits::default())?;
        let assignment = self.assignment.as_str();
        if let Some((hash,bytes,key))=tx.query_row("SELECT sha256,envelope,public_key FROM fusion_training_receipts_v1 WHERE assignment=?",[assignment],
            |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).optional().map_err(sql_error)?
        {
            if hash!=digest.to_string() || bytes!=self.envelope || key!=self.public_key {
                return Err(err(ErrorCode::DuplicateDifferent,"receipt differs from committed bytes"));
            }
        } else {
            tx.execute("INSERT INTO fusion_training_receipts_v1 VALUES(?,?,?,?)",params![assignment,digest.to_string(),self.envelope,self.public_key]).map_err(sql_error)?;
        }
        Ok(DurableAck {
            assignment: self.assignment.clone(),
            sha256: self.candidate.sha256,
            receipt_sha256: digest,
            status,
        })
    }
    pub(crate) fn accept(&self, tx: &Transaction<'_>) -> Result<DurableAck> {
        let state = validate_lease(tx, self)?;
        if state == "committed" {
            return self.receipt(tx, ReceiptState::Committed);
        }
        if state == "leased" {
            tx.execute(
                "UPDATE leases SET state='accepted' WHERE id=?",
                [self.assignment.as_str()],
            )
            .map_err(sql_error)?;
        }
        self.receipt(tx, ReceiptState::Accepted)
    }
    pub(crate) fn commit(&self, tx: &Transaction<'_>) -> Result<DurableAck> {
        let state = validate_lease(tx, self)?;
        if state == "committed" {
            return self.receipt(tx, ReceiptState::Committed);
        }
        if state != "accepted" {
            return Err(err(
                ErrorCode::InvalidTransition,
                "checkpoint requires an accepted receipt",
            ));
        }
        let ack = self.receipt(tx, ReceiptState::Committed)?;
        let id = self.expert.as_str();
        let (version,parent,frozen):(u64,String,String)=tx.query_row(
            "SELECT e.version,c.hash,c.frozen FROM experts e JOIN checkpoints c ON c.expert=e.id AND c.version=e.version WHERE e.id=?",
            [id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(sql_error)?;
        if parent != self.parent.to_string() || frozen != self.frozen.to_string() {
            return Err(err(ErrorCode::Stale, "expert parent or Frozen A changed"));
        }
        let saved: Cursor = tx
            .query_row(
                "SELECT epoch,cursor FROM fusion_accepted_progress_v1 WHERE expert=? AND version=?",
                params![id, version],
                |r| {
                    Ok(Cursor {
                        epoch: r.get(0)?,
                        index: r.get(1)?,
                    })
                },
            )
            .map_err(sql_error)?;
        if saved != self.predecessor {
            return Err(err(
                ErrorCode::Stale,
                "checkpoint does not own the current Train cursor",
            ));
        }
        let next = version
            .checked_add(1)
            .ok_or_else(|| err(ErrorCode::TooLarge, "checkpoint version exhausted"))?;
        tx.execute(
            "INSERT INTO checkpoints VALUES(?,?,?,?,?,NULL,?)",
            params![
                id,
                next,
                self.candidate.sha256.to_string(),
                frozen,
                parent,
                self.at.get()
            ],
        )
        .map_err(sql_error)?;
        tx.execute(
            "INSERT INTO fusion_accepted_progress_v1 VALUES(?,?,?,?)",
            params![id, next, self.accepted.epoch, self.accepted.index],
        )
        .map_err(sql_error)?;
        tx.execute("INSERT INTO train_positions VALUES(?,?,?) ON CONFLICT(expert) DO UPDATE SET epoch=excluded.epoch,cursor=excluded.cursor",
            params![id,self.accepted.epoch,self.accepted.index]).map_err(sql_error)?;
        tx.execute("UPDATE experts SET version=? WHERE id=?", params![next, id])
            .map_err(sql_error)?;
        tx.execute(
            "UPDATE leases SET state='committed' WHERE id=?",
            [self.assignment.as_str()],
        )
        .map_err(sql_error)?;
        Ok(ack)
    }
}

fn validate_lease(tx: &Transaction<'_>, checkpoint: &ExpertCommit) -> Result<String> {
    let (state,device,expert,expiry):(String,String,String,u64)=tx.query_row(
        "SELECT l.state,l.device,r.expert,l.expiry FROM leases l JOIN runs r ON r.id=l.run WHERE l.id=?",
        [checkpoint.assignment.as_str()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).map_err(sql_error)?;
    if device != checkpoint.device.as_str() || expert != checkpoint.expert.as_str() {
        return Err(err(
            ErrorCode::NotOwner,
            "receipt owner differs from the assigned Worker",
        ));
    }
    match state.as_str() {
        "accepted" | "committed" => Ok(state),
        "leased" if checkpoint.at.get() < expiry => Ok(state),
        _ => Err(err(ErrorCode::LeaseExpired, "expert lease unavailable")),
    }
}
