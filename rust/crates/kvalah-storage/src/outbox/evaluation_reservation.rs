use super::*;
use std::io::Write;

const STAGE: &str = "evaluation-reservation";
const BINDING: &str = "reservation.json";
const DISK_HOLD: &str = "metadata-space.bin";
const PAYLOAD: &str = "update.safetensors";
const MAX_RECEIPT_BYTES: u64 = 1 << 20;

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

impl FileOutbox {
    pub fn reserve_evaluation(&self, binding: &EvaluationReservation, now: u64) -> Result<()> {
        if binding.generation == 0
            || binding.generation > binding.expires_at
            || binding.expires_at <= now
        {
            return Err(err(ErrorCode::LeaseExpired, "evaluation authority expired"));
        }
        let _lock = self.publication_lock()?;
        self.recover_evaluation_locked(now)?;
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
        self.ensure_publication_capacity(MAX_RECEIPT_BYTES)?;
        let stage = files::ensure_dir(&self.root, STAGE)?;
        let result = (|| {
            files::replace(
                &stage,
                BINDING,
                &serde_json::to_vec(binding).map_err(delivery_serialization)?,
            )?;
            allocate(&stage, PAYLOAD, MAX_RECEIPT_BYTES)?;
            allocate(&stage, DISK_HOLD, 2 * MAX_ENTRY)?;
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
        let stage = self
            .evaluation_stage()?
            .ok_or_else(|| err(ErrorCode::Stale, "evaluation reservation no longer exists"))?;
        if stage_binding(&stage)? != *binding {
            return Err(err(ErrorCode::Stale, "evaluation reservation differs"));
        }
        if let Some(existing) = ready_metadata(&stage)? {
            if existing != metadata {
                return Err(err(
                    ErrorCode::DuplicateDifferent,
                    "evaluation receipt already sealed",
                ));
            }
        } else {
            let mut file = files::open_regular(&stage, PAYLOAD, true)?;
            file.write_all(receipt).map_err(io_error)?;
            file.set_len(entry.bytes).map_err(io_error)?;
            file.sync_all().map_err(io_error)?;
            drop(file);
            match stage.remove_file(DISK_HOLD) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(io_error(error)),
            }
            files::replace(&stage, "previous.json", metadata)?;
        }
        self.publish_evaluation_stage(stage, metadata, entry)
    }

    /// Repair a sealed receipt before examining the queue or accepting work.
    /// If computation was interrupted without a sealed result, its reservation
    /// still fences that generation until the signed authority expires.
    pub fn recover_evaluation(&self, now: u64) -> Result<bool> {
        if self.evaluation_stage()?.is_none() {
            return Ok(false);
        }
        let _lock = self.publication_lock()?;
        self.recover_evaluation_locked(now)?;
        Ok(self.evaluation_stage()?.is_some())
    }

    pub fn cancel_evaluation_reservation(&self, binding: &EvaluationReservation) -> Result<()> {
        if self.evaluation_stage()?.is_none() {
            return Ok(());
        }
        let _lock = self.publication_lock()?;
        if let Some(stage) = self.evaluation_stage()?
            && stage_binding(&stage)? == *binding
            && ready_metadata(&stage)?.is_none()
        {
            drop(stage);
            self.remove_evaluation_stage()?;
        }
        Ok(())
    }

    fn recover_evaluation_locked(&self, now: u64) -> Result<()> {
        let Some(stage) = self.evaluation_stage()? else {
            return Ok(());
        };
        let metadata = ready_metadata(&stage)?;
        let binding = match stage_binding(&stage) {
            Ok(binding) => binding,
            Err(error) if error.code == ErrorCode::NotFound && metadata.is_none() => {
                // Creation stopped before the reservation was durable.
                drop(stage);
                return self.remove_evaluation_stage();
            }
            Err(error) => return Err(error),
        };
        if let Some(metadata) = metadata {
            let entry = bound_entry(&binding, &metadata)?;
            self.publish_evaluation_stage(stage, &metadata, entry)?;
        } else if binding.expires_at <= now {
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
        drop(stage);
        self.root
            .rename(STAGE, &self.root, name)
            .map_err(io_error)?;
        files::sync_directory(&self.root)?;
        Ok(entry)
    }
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
