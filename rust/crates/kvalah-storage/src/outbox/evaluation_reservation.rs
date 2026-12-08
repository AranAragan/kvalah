use super::*;
use std::io::{Seek, SeekFrom, Write};

const STAGE: &str = "evaluation-reservation";
const BINDING: &str = "reservation.json";
const RECOVERY: &str = "reconciliation.json";
const DISK_HOLD: &str = "metadata-space.bin";
const PAYLOAD: &str = "update.safetensors";
const MAX_RECEIPT_BYTES: u64 = 1 << 20;
pub(super) const SEAL: &str = "receipt-journal.bin";
const WRITING: &[u8; 8] = b"KC2ERUN1";
const COMPLETE: &[u8; 8] = b"KC2EDON1";
const HEADER: usize = 48;
const SEAL_BYTES: u64 = HEADER as u64 + MAX_ENTRY + MAX_RECEIPT_BYTES;

/// One outstanding Native Evaluation per worker profile. The generation is
/// taken from the signed assignment and stays fixed during lease renewal.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationReservation {
    pub assignment_id: AssignmentId,
    pub assignment_sha256: Sha256Digest,
    pub generation: u64,
    pub expires_at: u64,
}

/// Authorization to ask about one retained assignment. The Worker validates
/// the envelope and the current enrollment before using this context.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationRecovery {
    pub version: u8,
    pub assignment: Value,
    pub authority: Sha256Digest,
    pub original_session: kvalah_core::SessionId,
}

impl FileOutbox {
    pub fn reserve_evaluation(&self, binding: &EvaluationReservation, now: u64) -> Result<()> {
        self.reserve_with_context(binding, None, now)
    }

    pub fn reserve_recoverable_evaluation(
        &self,
        binding: &EvaluationReservation,
        context: &EvaluationRecovery,
        now: u64,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(context).map_err(delivery_serialization)?;
        if context.version != 1 || bytes.len() as u64 > MAX_ENTRY {
            return Err(err(
                ErrorCode::InvalidSchema,
                "invalid evaluation recovery context",
            ));
        }
        self.reserve_with_context(binding, Some(&bytes), now)
    }

    fn reserve_with_context(
        &self,
        binding: &EvaluationReservation,
        context: Option<&[u8]>,
        now: u64,
    ) -> Result<()> {
        if binding.generation == 0
            || binding.generation > binding.expires_at
            || binding.expires_at <= now
        {
            return Err(err(ErrorCode::LeaseExpired, "evaluation authority expired"));
        }
        let _lock = self.publication_lock()?;
        self.recover_evaluation_locked(context.is_none().then_some(now))?;
        if let Some(stage) = self.evaluation_stage()? {
            let prior = stage_binding(&stage)?;
            return Err(if prior == *binding {
                err(ErrorCode::Stale, "evaluation execution already reserved")
            } else {
                err(ErrorCode::RateLimited, "evaluation outbox slot is busy")
            });
        }
        if !self.pending()?.is_empty() {
            return Err(err(
                ErrorCode::RateLimited,
                "evaluation outbox awaits acknowledgement",
            ));
        }
        self.ensure_publication_capacity(
            MAX_RECEIPT_BYTES + SEAL_BYTES + context.map_or(0, |bytes| bytes.len() as u64),
        )?;
        let stage = files::ensure_dir(&self.root, STAGE)?;
        let result = (|| {
            if let Some(context) = context {
                files::replace(&stage, RECOVERY, context)?;
            }
            allocate(&stage, PAYLOAD, MAX_RECEIPT_BYTES)?;
            allocate(&stage, DISK_HOLD, 2 * MAX_ENTRY)?;
            allocate(&stage, SEAL, SEAL_BYTES)?;
            files::replace(
                &stage,
                BINDING,
                &serde_json::to_vec(binding).map_err(delivery_serialization)?,
            )?;
            files::sync_directory(&stage)?;
            files::sync_directory(&self.root)
        })();
        if result.is_err() {
            drop(stage);
            self.remove_evaluation_stage()?;
        }
        result
    }

    pub fn put_reserved_evaluation(
        &self,
        binding: &EvaluationReservation,
        metadata: &[u8],
        receipt: &[u8],
    ) -> Result<OutboxEntry> {
        self.put_reserved_evaluation_before_publish(binding, metadata, receipt, || Ok(()))
    }

    pub fn mark_evaluation_running(&self, binding: &EvaluationReservation) -> Result<()> {
        let _lock = self.publication_lock()?;
        let stage = self.checked_evaluation_stage(binding)?;
        let mut log = files::open_regular(&stage, SEAL, true)?;
        let mut header = [0; HEADER];
        log.read_exact(&mut header).map_err(io_error)?;
        if header != [0; HEADER] {
            return Err(err(ErrorCode::Stale, "evaluation already started"));
        }
        log.seek(SeekFrom::Start(0)).map_err(io_error)?;
        log.write_all(WRITING).map_err(io_error)?;
        log.sync_all().map_err(io_error)
    }

    pub fn put_reserved_evaluation_before_publish(
        &self,
        binding: &EvaluationReservation,
        metadata: &[u8],
        receipt: &[u8],
        before_publish: impl FnOnce() -> Result<()>,
    ) -> Result<OutboxEntry> {
        let _lock = self.publication_lock()?;
        let entry = bound_entry(binding, metadata)?;
        if entry.state != "pending" {
            return Err(err(
                ErrorCode::InvalidTransition,
                "evaluation receipt must be pending",
            ));
        }
        if entry.bytes != receipt.len() as u64 || sha256(receipt) != entry.payload_sha256 {
            return Err(err(ErrorCode::HashMismatch, "evaluation receipt differs"));
        }
        let stage = self.checked_evaluation_stage(binding)?;
        if let Some((existing, payload)) = sealed_receipt(&stage)? {
            if existing != metadata || payload != receipt {
                return Err(err(
                    ErrorCode::DuplicateDifferent,
                    "evaluation receipt already sealed",
                ));
            }
        } else {
            if let Some(existing) = ready_metadata(&stage)?
                && existing != metadata
            {
                return Err(err(
                    ErrorCode::DuplicateDifferent,
                    "evaluation metadata differs",
                ));
            }
            seal_receipt(&stage, metadata, receipt)?;
        }
        before_publish()?;
        prepare_sealed_publication(&stage, metadata, receipt)?;
        self.publish_evaluation_stage(stage, metadata, entry)
    }

    pub fn has_ready_evaluation(&self, binding: &EvaluationReservation) -> Result<bool> {
        let _lock = self.publication_lock()?;
        if let Some(stage) = self.evaluation_stage()?
            && stage_binding(&stage)? == *binding
            && has_result(&stage)?
        {
            return Ok(true);
        }
        // Another role may have published or acknowledged the seal between
        // a publication error and the caller deciding whether to release.
        for entry in self.entries(|_| true)? {
            if bound_entry(binding, &self.record(entry.key)?).is_ok() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Repair a sealed receipt before examining the queue or accepting work.
    /// If computation was interrupted without a sealed result, its reservation
    /// still fences that generation until the signed authority expires.
    pub fn recover_evaluation(&self, now: u64) -> Result<bool> {
        self.recover_evaluation_stage(Some(now))
    }

    /// Replay fully sealed receipts while retaining an interrupted Native
    /// reservation until its owner verifies a terminal disposition.
    pub fn recover_native_evaluation(&self) -> Result<bool> {
        self.recover_evaluation_stage(None)
    }

    fn recover_evaluation_stage(&self, legacy_expiry: Option<u64>) -> Result<bool> {
        if self.evaluation_stage()?.is_none() {
            return Ok(false);
        }
        let _lock = self.publication_lock()?;
        self.recover_evaluation_locked(legacy_expiry)?;
        Ok(self.evaluation_stage()?.is_some())
    }

    pub fn unsealed_evaluation(
        &self,
    ) -> Result<Option<(EvaluationReservation, Option<EvaluationRecovery>)>> {
        if self.evaluation_stage()?.is_none() {
            return Ok(None);
        }
        let _lock = self.publication_lock()?;
        // A restart can find the directory before its binding was published.
        // The same replay also preserves a seal written before publication.
        self.recover_evaluation_locked(None)?;
        let Some(stage) = self.evaluation_stage()? else {
            return Ok(None);
        };
        if has_result(&stage)? {
            return Ok(None);
        }
        let binding = stage_binding(&stage)?;
        let recovery = match files::read_bounded(&stage, RECOVERY, MAX_ENTRY) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(delivery_serialization)?),
            Err(error) if error.code == ErrorCode::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Some((binding, recovery)))
    }

    pub fn cancel_evaluation_reservation(&self, binding: &EvaluationReservation) -> Result<()> {
        if self.evaluation_stage()?.is_none() {
            return Ok(());
        }
        let _lock = self.publication_lock()?;
        if let Some(stage) = self.evaluation_stage()?
            && stage_binding(&stage)? == *binding
            && !has_result(&stage)?
        {
            drop(stage);
            self.remove_evaluation_stage()?;
        }
        Ok(())
    }

    fn recover_evaluation_locked(&self, legacy_expiry: Option<u64>) -> Result<()> {
        let Some(stage) = self.evaluation_stage()? else {
            return Ok(());
        };
        let metadata = ready_metadata(&stage)?;
        let sealed = sealed_receipt(&stage)?;
        let binding = match stage_binding(&stage) {
            Ok(binding) => binding,
            Err(error)
                if error.code == ErrorCode::NotFound && metadata.is_none() && sealed.is_none() =>
            {
                // Creation stopped before the reservation was durable.
                drop(stage);
                return self.remove_evaluation_stage();
            }
            Err(error) => return Err(error),
        };
        if let Some((metadata, payload)) = sealed {
            let entry = bound_entry(&binding, &metadata)?;
            prepare_sealed_publication(&stage, &metadata, &payload)?;
            self.publish_evaluation_stage(stage, &metadata, entry)?;
        } else if let Some(metadata) = metadata {
            let entry = bound_entry(&binding, &metadata)?;
            self.publish_evaluation_stage(stage, &metadata, entry)?;
        } else if legacy_expiry.is_some_and(|now| binding.expires_at <= now)
            && matches!(files::regular(&stage, RECOVERY), Err(error) if error.code == ErrorCode::NotFound)
            && !legacy_unmarked_result(&stage)?
        {
            drop(stage);
            self.remove_evaluation_stage()?;
        }
        Ok(())
    }

    fn evaluation_stage(&self) -> Result<Option<Dir>> {
        match files::subdir(&self.root, Path::new(STAGE)) {
            Ok(dir) => Ok(Some(dir)),
            Err(error) if error.code == ErrorCode::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn checked_evaluation_stage(&self, binding: &EvaluationReservation) -> Result<Dir> {
        let stage = self
            .evaluation_stage()?
            .ok_or_else(|| err(ErrorCode::Stale, "evaluation reservation no longer exists"))?;
        if stage_binding(&stage)? != *binding {
            return Err(err(ErrorCode::Stale, "evaluation reservation differs"));
        }
        Ok(stage)
    }

    fn remove_evaluation_stage(&self) -> Result<()> {
        self.root.remove_dir_all(STAGE).map_err(io_error)?;
        files::sync_directory(&self.root)
    }

    fn publish_evaluation_stage(
        &self,
        stage: Dir,
        metadata: &[u8],
        entry: OutboxEntry,
    ) -> Result<OutboxEntry> {
        let payload = files::read_bounded(&stage, PAYLOAD, MAX_RECEIPT_BYTES)?;
        if payload.len() as u64 != entry.bytes || sha256(&payload) != entry.payload_sha256 {
            return Err(err(
                ErrorCode::HashMismatch,
                "sealed evaluation receipt differs",
            ));
        }
        let name = entry.key.to_string();
        if let Ok((_, prior, stored)) = self.raw(entry.key) {
            let reviewed = bound_entry(&stage_binding(&stage)?, &stored)?;
            if reviewed.payload_sha256 != entry.payload_sha256 {
                return Err(err(
                    ErrorCode::DuplicateDifferent,
                    "published evaluation receipt differs",
                ));
            }
            self.bytes(entry.key)?;
            drop(stage);
            self.remove_evaluation_stage()?;
            return Ok(prior);
        }
        if !matches!(files::read_bounded(&stage, "meta.json", MAX_ENTRY), Ok(old) if old == metadata)
        {
            files::replace(&stage, "meta.json", metadata)?;
        }
        remove_optional(&stage, RECOVERY)?;
        remove_optional(&stage, SEAL)?;
        drop(stage);
        self.root
            .rename(STAGE, &self.root, name)
            .map_err(io_error)?;
        files::sync_directory(&self.root)?;
        Ok(entry)
    }
}

fn remove_optional(stage: &Dir, name: &str) -> Result<()> {
    match stage.remove_file(name) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

fn prepare_sealed_publication(stage: &Dir, metadata: &[u8], receipt: &[u8]) -> Result<()> {
    if let Some(existing) = ready_metadata(stage)?
        && existing != metadata
    {
        return Err(err(
            ErrorCode::HashMismatch,
            "evaluation publication differs from its journal",
        ));
    }
    let mut target = files::open_regular(stage, PAYLOAD, true)?;
    target.write_all(receipt).map_err(io_error)?;
    target.set_len(receipt.len() as u64).map_err(io_error)?;
    target.sync_all().map_err(io_error)?;
    drop(target);
    // The bounded journal is already durable. Free only workspace for the
    // metadata replacements. Recovery can still recreate both after a crash.
    remove_optional(stage, DISK_HOLD)?;
    files::replace(stage, "previous.json", metadata)
}

fn seal_receipt(stage: &Dir, metadata: &[u8], receipt: &[u8]) -> Result<()> {
    let mut journal = files::open_regular(stage, SEAL, true)?;
    let body = [metadata, receipt].concat();
    journal
        .seek(SeekFrom::Start(HEADER as u64))
        .map_err(io_error)?;
    journal.write_all(&body).map_err(io_error)?;
    let mut header = [0; HEADER];
    header[..8].copy_from_slice(COMPLETE);
    header[8..12].copy_from_slice(&(metadata.len() as u32).to_be_bytes());
    header[12..16].copy_from_slice(&(receipt.len() as u32).to_be_bytes());
    header[16..].copy_from_slice(sha256(&body).as_bytes());
    journal.seek(SeekFrom::Start(0)).map_err(io_error)?;
    journal.write_all(&header).map_err(io_error)?;
    journal.sync_all().map_err(io_error)
}

fn sealed_receipt(stage: &Dir) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut journal = match files::regular(stage, SEAL) {
        Ok(file) => file,
        Err(error) if error.code == ErrorCode::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let bad = || {
        err(
            ErrorCode::HashMismatch,
            "invalid evaluation receipt journal",
        )
    };
    let mut header = [0; HEADER];
    journal.read_exact(&mut header).map_err(io_error)?;
    if header == [0; HEADER] || (&header[..8] == WRITING && header[8..] == [0; HEADER - 8]) {
        return Ok(None);
    }
    if &header[..8] != COMPLETE {
        return Err(bad());
    }
    let metadata = u32::from_be_bytes(header[8..12].try_into().expect("length field")) as usize;
    let receipt = u32::from_be_bytes(header[12..16].try_into().expect("length field")) as usize;
    if metadata == 0
        || metadata > MAX_ENTRY as usize
        || receipt == 0
        || receipt > MAX_RECEIPT_BYTES as usize
    {
        return Err(bad());
    }
    let mut body = vec![0; metadata + receipt];
    journal.read_exact(&mut body).map_err(io_error)?;
    if sha256(&body).as_bytes() != &header[16..] {
        return Err(bad());
    }
    let receipt = body.split_off(metadata);
    Ok(Some((body, receipt)))
}

fn legacy_unmarked_result(stage: &Dir) -> Result<bool> {
    // In old layouts a missing hold can mean a synced receipt with failed
    // metadata. Keep those bytes for inspection even after signed expiry.
    for name in [SEAL, DISK_HOLD] {
        match files::regular(stage, name) {
            Ok(_) => return Ok(false),
            Err(error) if error.code == ErrorCode::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    match files::regular(stage, PAYLOAD) {
        Ok(_) => Ok(true),
        Err(error) if error.code == ErrorCode::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn has_result(stage: &Dir) -> Result<bool> {
    Ok(sealed_receipt(stage)?.is_some()
        || ready_metadata(stage)?.is_some()
        || legacy_unmarked_result(stage)?)
}

fn allocate(stage: &Dir, name: &str, bytes: u64) -> Result<()> {
    let mut target = files::create_file(stage, name)?;
    let block = [0; 16 * 1024];
    let mut remaining = bytes;
    while remaining > 0 {
        let chunk = remaining.min(block.len() as u64) as usize;
        target.write_all(&block[..chunk]).map_err(io_error)?;
        remaining -= chunk as u64;
    }
    target.sync_all().map_err(io_error)
}

fn stage_binding(stage: &Dir) -> Result<EvaluationReservation> {
    let bytes = files::read_bounded(stage, BINDING, MAX_ENTRY)?;
    serde_json::from_slice(&bytes).map_err(delivery_serialization)
}

fn ready_metadata(stage: &Dir) -> Result<Option<Vec<u8>>> {
    match files::read_bounded(stage, "previous.json", MAX_ENTRY) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.code == ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn bound_entry(binding: &EvaluationReservation, metadata: &[u8]) -> Result<OutboxEntry> {
    let entry = OutboxEntry::parse(metadata)?;
    let value: Value = serde_json::from_slice(metadata).map_err(delivery_serialization)?;
    let expected = binding.assignment_id.to_string();
    if value["scope"] != "fusion-evaluation"
        || entry.task.task_id != expected
        || entry.task.lease_id != expected
        || value["assignment_binding"]
            != serde_json::json!({"sha256":binding.assignment_sha256,"generation":binding.generation})
        || entry.bytes == 0
        || entry.bytes > MAX_RECEIPT_BYTES
    {
        return Err(err(
            ErrorCode::InvalidSchema,
            "evaluation outbox binding differs",
        ));
    }
    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durable_recovery_survives_expiry_and_cannot_remove_a_late_seal() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let binding = reservation("da00b6df-3bac-4358-ab9b-e39b9118c894", 100);
        let context = EvaluationRecovery {
            version: 1,
            assignment: serde_json::json!({"one":"verified by the Worker"}),
            authority: sha256(b"authority"),
            original_session: "ses-recovery".parse().unwrap(),
        };
        let outbox = FileOutbox::open(temp.path()).unwrap();
        outbox
            .reserve_recoverable_evaluation(&binding, &context, 5)
            .unwrap();
        outbox.mark_evaluation_running(&binding).unwrap();
        drop(outbox);
        let reopened = FileOutbox::open(temp.path()).unwrap();
        assert!(reopened.recover_evaluation(binding.expires_at + 1).unwrap());
        let (retained, proof) = reopened.unsealed_evaluation().unwrap().unwrap();
        assert_eq!(retained, binding);
        assert_eq!(proof.unwrap().original_session, context.original_session);
        let wrong = EvaluationReservation {
            generation: 101,
            ..binding.clone()
        };
        reopened.cancel_evaluation_reservation(&wrong).unwrap();
        assert!(reopened.unsealed_evaluation().unwrap().is_some());
        let result = b"original receipt";
        let metadata = serde_json::to_vec(&metadata(&binding, result)).unwrap();
        assert!(
            reopened
                .put_reserved_evaluation_before_publish(&binding, &metadata, result, || Err(err(
                    ErrorCode::Unavailable,
                    "fixture metadata failure"
                )))
                .is_err()
        );
        reopened.cancel_evaluation_reservation(&binding).unwrap();
        assert!(reopened.has_ready_evaluation(&binding).unwrap());
        reopened.recover_evaluation(binding.expires_at + 1).unwrap();
        let entry = reopened.pending().unwrap().pop().unwrap();
        assert_eq!(entry.payload_sha256, sha256(result));
    }

    #[test]
    fn native_replay_retains_legacy_binding_without_proof() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let binding = reservation("da00b6df-3bac-4358-ab9b-e39b9118c894", 100);
        let outbox = FileOutbox::open(temp.path()).unwrap();
        outbox.reserve_evaluation(&binding, 5).unwrap();
        outbox.mark_evaluation_running(&binding).unwrap();
        drop(outbox);
        let reopened = FileOutbox::open(temp.path()).unwrap();
        assert!(reopened.recover_native_evaluation().unwrap());
        let (retained, proof) = reopened.unsealed_evaluation().unwrap().unwrap();
        assert_eq!(retained, binding);
        assert!(proof.is_none());
    }

    #[test]
    fn reconciliation_discards_only_creation_stopped_before_binding() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let outbox = FileOutbox::open(temp.path()).unwrap();
        let incomplete = files::ensure_dir(&outbox.root, STAGE).unwrap();
        files::replace(&incomplete, RECOVERY, b"creation interrupted").unwrap();
        drop(incomplete);
        assert!(outbox.unsealed_evaluation().unwrap().is_none());
        assert!(outbox.evaluation_stage().unwrap().is_none());
    }
    use serde_json::json;

    fn reservation(id: &str, generation: u64) -> EvaluationReservation {
        EvaluationReservation {
            assignment_id: id.parse().unwrap(),
            assignment_sha256: sha256(format!("{id}-{generation}").as_bytes()),
            generation,
            expires_at: 10_000,
        }
    }

    fn metadata(binding: &EvaluationReservation, receipt: &[u8]) -> Value {
        let id = &binding.assignment_id;
        let digest = sha256(receipt);
        let key = sha256(format!("kc2-update|{id}|{id}|{digest}").as_bytes());
        json!({"scope":"fusion-evaluation","key":key,"task":{"task_id":id,"lease_id":id},
            "assignment_binding":{"sha256":binding.assignment_sha256,"generation":binding.generation},
            "bytes":receipt.len(),"payload_sha256":digest,"created_at":100,"state":"pending",
            "evaluation_id":"synthetic-evaluation"})
    }

    #[test]
    fn reservation_persists_capacity_and_fences_the_exact_assignment_generation() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let reservation_id = "task-000000000001";
        let binding = reservation(reservation_id, 5_000);
        let other = reservation(reservation_id, 6_000);
        let box1 = FileOutbox::open(temp.path()).unwrap();
        box1.reserve_evaluation(&binding, 100).unwrap();
        assert_eq!(
            std::fs::metadata(temp.path().join(STAGE).join(PAYLOAD))
                .unwrap()
                .len(),
            MAX_RECEIPT_BYTES
        );
        assert_eq!(
            std::fs::metadata(temp.path().join(STAGE).join(DISK_HOLD))
                .unwrap()
                .len(),
            2 * MAX_ENTRY
        );
        drop(box1);
        let box2 = FileOutbox::open(temp.path()).unwrap();
        box2.recover_evaluation(200).unwrap();
        assert_eq!(
            box2.reserve_evaluation(&binding, 200).unwrap_err().code,
            ErrorCode::Stale
        );
        assert_eq!(
            box2.reserve_evaluation(&other, 200).unwrap_err().code,
            ErrorCode::RateLimited
        );
        box2.cancel_evaluation_reservation(&other).unwrap();
        assert!(temp.path().join(STAGE).is_dir());
        box2.cancel_evaluation_reservation(&binding).unwrap();
        assert!(!temp.path().join(STAGE).exists());
        box2.reserve_evaluation(&other, 300).unwrap();
        box2.recover_evaluation(10_000).unwrap();
        assert!(!temp.path().join(STAGE).exists());
    }

    #[test]
    fn publication_failure_before_both_metadata_files_keeps_the_original_result() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let binding = reservation("task-000000000003", 5_000);
        let stranger = reservation("task-000000000004", 6_000);
        let bytes = b"the exact original signed envelope";
        let metadata = serde_json::to_vec(&metadata(&binding, bytes)).unwrap();
        let outbox = FileOutbox::open(temp.path()).unwrap();
        outbox.reserve_evaluation(&binding, 100).unwrap();
        assert!(!outbox.has_ready_evaluation(&binding).unwrap());
        outbox.mark_evaluation_running(&binding).unwrap();
        assert!(!outbox.has_ready_evaluation(&binding).unwrap());
        assert_eq!(
            outbox.mark_evaluation_running(&binding).unwrap_err().code,
            ErrorCode::Stale
        );
        let folder = temp.path().join(STAGE);
        let error = outbox
            .put_reserved_evaluation_before_publish(&binding, &metadata, bytes, || {
                assert!(!folder.join("meta.json").exists());
                assert!(!folder.join("previous.json").exists());
                assert!(folder.join(DISK_HOLD).is_file());
                Err(err(
                    ErrorCode::DiskSpace,
                    "injected first metadata publication failure",
                ))
            })
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::DiskSpace);
        assert!(outbox.has_ready_evaluation(&binding).unwrap());
        assert!(!outbox.has_ready_evaluation(&stranger).unwrap());
        outbox.cancel_evaluation_reservation(&binding).unwrap();
        assert!(outbox.pending().unwrap().is_empty());
        drop(outbox);

        let reopened = FileOutbox::open(temp.path()).unwrap();
        assert!(!reopened.recover_evaluation(5_001).unwrap());
        let entry = reopened.pending().unwrap().pop().unwrap();
        assert_eq!(reopened.record(entry.key).unwrap(), metadata);
        let mut original = Vec::new();
        reopened
            .bytes(entry.key)
            .unwrap()
            .read_to_end(&mut original)
            .unwrap();
        assert_eq!(original, bytes);
        assert_eq!(entry.payload_sha256, sha256(bytes));
        assert_eq!(
            reopened
                .reserve_evaluation(&stranger, 5_002)
                .unwrap_err()
                .code,
            ErrorCode::RateLimited
        );
    }

    #[test]
    fn recovery_publishes_a_sealed_receipt_and_lost_ack_does_not_open_capacity() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let outbox = FileOutbox::open(temp.path()).unwrap();
        let binding = reservation("task-000000000001", 5_000);
        let other = reservation("task-000000000002", 6_000);
        let receipt = b"synthetic evaluation receipt";
        let metadata = metadata(&binding, receipt);
        let bytes = serde_json::to_vec(&metadata).unwrap();
        outbox.reserve_evaluation(&binding, 100).unwrap();
        assert_eq!(
            outbox
                .put_reserved_evaluation(&other, &bytes, receipt)
                .unwrap_err()
                .code,
            ErrorCode::InvalidSchema,
        );
        assert_eq!(
            outbox
                .put_reserved_evaluation(&binding, &bytes, b"corrupt receipt")
                .unwrap_err()
                .code,
            ErrorCode::HashMismatch,
        );

        // Interrupt after the payload and its first metadata generation are durable.
        let stage = outbox.evaluation_stage().unwrap().unwrap();
        let mut file = files::open_regular(&stage, PAYLOAD, true).unwrap();
        file.write_all(receipt).unwrap();
        file.set_len(receipt.len() as u64).unwrap();
        file.sync_all().unwrap();
        drop(file);
        stage.remove_file(DISK_HOLD).unwrap();
        files::replace(&stage, "previous.json", &bytes).unwrap();
        drop(stage);
        drop(outbox);

        let reopened = FileOutbox::open(temp.path()).unwrap();
        reopened.cancel_evaluation_reservation(&binding).unwrap();
        reopened.recover_evaluation(200).unwrap();
        reopened.recover_evaluation(200).unwrap();
        let entries = reopened.pending().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].payload_sha256, sha256(receipt));
        assert_eq!(
            reopened.reserve_evaluation(&other, 200).unwrap_err().code,
            ErrorCode::RateLimited
        );
        let key = entries[0].key;
        assert_eq!(reopened.record(key).unwrap(), bytes);
        let mut readback = Vec::new();
        reopened
            .bytes(key)
            .unwrap()
            .read_to_end(&mut readback)
            .unwrap();
        assert_eq!(readback, receipt);
        let mut ack = json!({"status":"COMPLETE","assignment_id":binding.assignment_id,
            "evaluation_id":"synthetic-evaluation","receipt_sha256":sha256(b"other")});
        let at = Timestamp::try_from(300).unwrap();
        assert!(reopened.acknowledge_evaluation(key, &ack, at).is_err());
        assert_eq!(reopened.pending().unwrap().len(), 1);
        ack["receipt_sha256"] = json!(sha256(receipt));
        assert_eq!(
            reopened.acknowledge_evaluation(key, &ack, at).unwrap(),
            ReceiptState::Committed
        );
        assert!(reopened.pending().unwrap().is_empty());
        reopened.reserve_evaluation(&other, 301).unwrap();
    }
}
