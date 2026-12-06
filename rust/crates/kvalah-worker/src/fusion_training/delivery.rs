use super::*;
use crate::{FaultPoint, execution::now_timestamp};
use kvalah_fusion::training_evidence::verify_receipt;
use kvalah_storage::{DeliveryState, OutboxEntry, ReceiptState};
use kvalah_transport::{CancellationToken, Diagnostic};
use std::{collections::BTreeSet, io::Cursor, time::Duration};

impl Worker {
    pub(super) fn stage_fusion(
        &self,
        job: &Assignment,
        result: &Value,
        progress: &super::run::Progress,
        metrics: &Value,
        update: &[u8],
    ) -> Result<Option<OutboxEntry>> {
        let events = &progress.events;
        let governor = &progress.governor;
        let digest = sha256(update);
        if result["sha256"] != json!(digest)
            || result["steps"] != job.steps
            || result["supervised_tokens"] != job.tokens
            || result["frozen_unchanged"] != true
            || events.len() as u64 != job.steps
        {
            return Err(failure(
                ErrorCode::TokenMismatch,
                "Fusion result differs from assigned work",
            ));
        }
        // loaded_runtime is constructed from the probe of the process which executed the job.
        let record = json!({"format":"kvalah-fusion-training-receipt/1","assignment_id":job.id,"device_id":self.device(),
            "parent_sha256":job.expert.sha256,"train_sha256":job.train.sha256,"round_contract_sha256":job.value["round_contract_sha256"],
            "runtime":result["loaded_runtime"],"steps":job.steps,"supervised_tokens":job.tokens,"update_sha256":digest,"metrics":metrics,
            "governor_events":governor,"frozen_unchanged":true,"status":"UPDATE_READY"});
        let upload_layout = if let Some(width) = self.remote.preferred_upload_width() {
            Some(StreamLayout::index_with_parts(
                &mut Cursor::new(update),
                ARTIFACT_LIMIT,
                width,
            )?)
        } else {
            None
        };
        let authority = progress.signing_lease.as_ref().unwrap_or(&job.envelope);
        let receipt =
            self.remote
                .sign_training(&bytes(authority)?, &job.authority, digest, &record)?;
        let checked = verify_receipt(
            &job.value,
            &receipt,
            self.remote.public_key(),
            digest,
            job.tokens,
        )?;
        let key = sha256(format!("kc2-update|{}|{}|{digest}", job.id, job.id).as_bytes());
        let meta = json!({"key":key,"scope":"fusion-training","task":{"task_id":job.id,"lease_id":job.id},"state":"pending",
            "created_at":wire::wall_ms(),"payload_sha256":digest,"bytes":update.len(),"receipt_sha256":checked.digest(),
            "assignment":job.envelope,"signing_lease":progress.signing_lease,"authority":job.authority.spki_base64()?,"receipt":receipt,"step_events":events,"telemetry":metrics,"upload_layout":upload_layout});
        if self.inject_fault(FaultPoint::BeforeJournal) {
            return Ok(None);
        }
        let started = std::time::Instant::now();
        let entry = self.managed_outbox()?.put(&canonical(&meta)?, update)?;
        {
            let mut s = self.state.lock().unwrap();
            s.snapshot.journal_bytes += entry.bytes;
            s.snapshot.journal_ms += started.elapsed().as_secs_f64() * 1000.;
        }
        if self.inject_fault(FaultPoint::AfterJournal) {
            return Ok(None);
        }
        Ok(Some(entry))
    }

    pub(super) async fn deliver_fusion(
        &self,
        outbox: &FileOutbox,
        entry: &OutboxEntry,
        stop: &CancellationToken,
    ) -> Result<()> {
        self.training_allowed()?;
        let meta: Value =
            serde_json::from_slice(&outbox.record(entry.key)?).map_err(|_| invalid())?;
        let key = meta["authority"].as_str().ok_or_else(invalid)?;
        self.store.verify_training_authority(key)?;
        let authority = PublicIdentity::from_spki_b64(key)?;
        let proof = verify_envelope(&bytes(&meta["assignment"])?, &authority)?;
        let manifest: Value =
            serde_json::from_slice(proof.canonical_payload()).map_err(|_| invalid())?;
        let id: AssignmentId = field(&manifest["id"])?;
        if proof.kind() != &EnvelopeKind::Manifest
            || meta["scope"] != "fusion-training"
            || manifest["device"] != self.device().as_str()
            || meta["task"]["task_id"] != id.as_str()
        {
            return Err(invalid());
        }
        let tokens = field(&manifest["expected_tokens"])?;
        let receipt = verify_receipt(
            &manifest,
            &meta["receipt"],
            self.remote.public_key(),
            entry.payload_sha256,
            tokens,
        )?;
        if meta["receipt_sha256"] != json!(receipt.digest()) {
            return Err(failure(ErrorCode::HashMismatch, "changed training receipt"));
        }
        let base = format!("{BASE}/{id}");
        self.phase("UPLOADING", Some(id.to_string()));
        let mut status = self.remote.get(&format!("{base}/status"), stop).await?;
        if status["id"] != id.as_str() {
            return Err(failure(
                ErrorCode::NotOwner,
                "Fusion status belongs to another assignment",
            ));
        }
        if status["status"] == "pending" {
            let events = meta["step_events"].as_array().ok_or_else(invalid)?;
            for batch in events.chunks(32) {
                self.training_allowed()?;
                let renewed = self
                    .remote
                    .post(
                        &format!("{base}/renew"),
                        json!({"delivery":true,"phase":"UPLOADING",
                    "step":manifest["training"]["local_steps"],"step_events":batch}),
                        stop,
                    )
                    .await?;
                if matches!(
                    renewed["control"]["state"].as_str(),
                    Some("CANCELLED" | "RESTART_REQUIRED")
                ) {
                    outbox.note_delivery(
                        entry.key,
                        DeliveryState::Expired,
                        None,
                        now_timestamp()?,
                    )?;
                    return Err(failure(ErrorCode::Stale, "managed assignment closed"));
                }
                let expected: Vec<_> = batch.iter().map(|e| &e["step"]).collect();
                if renewed["step_ack"] != json!(expected) {
                    return Err(failure(
                        ErrorCode::Unavailable,
                        "step evidence awaiting acknowledgement",
                    ));
                }
            }
            let mut file = outbox.bytes(entry.key)?;
            // Records created before automatic layout selection may already have
            // a registered 4 MiB descriptor. Keep their original geometry on replay.
            let layout = if meta["upload_layout"].is_null() {
                StreamLayout::index(&mut file, ARTIFACT_LIMIT)?
            } else {
                field::<StreamLayout>(&meta["upload_layout"])?
            };
            layout.validate()?;
            if layout.sha256 != entry.payload_sha256 || layout.bytes != entry.bytes {
                return Err(failure(ErrorCode::HashMismatch, "managed update changed"));
            }
            let upload = format!("{base}/upload");
            let begin = self
                .remote
                .post(
                    &format!("{upload}/begin"),
                    json!({"artifact":layout,"tokens":tokens}),
                    stop,
                )
                .await?;
            if begin["receipt"].is_object() {
                status = begin["receipt"].clone();
            } else {
                let missing: Vec<usize> = field(&begin["missing"])?;
                let mut seen = BTreeSet::new();
                for i in missing {
                    let part = layout
                        .parts
                        .get(i)
                        .filter(|_| seen.insert(i))
                        .ok_or_else(invalid)?;
                    self.training_allowed()?;
                    let deadline: u64 = field(&manifest["round_deadline_at"])?;
                    let remaining = deadline.saturating_sub(self.remote.now());
                    if remaining == 0 {
                        return Err(failure(
                            ErrorCode::LeaseExpired,
                            "managed upload deadline elapsed",
                        ));
                    }
                    self.remote.check_upload_window(
                        part.bytes as usize,
                        Duration::from_millis(remaining),
                    )?;
                    self.authorize_transfer(part.bytes).await?;
                    let data = layout.read_part(&mut file, i)?;
                    let delivery = tokio::time::timeout(
                        Duration::from_millis(remaining),
                        self.remote.upload_managed_part(
                            &format!("{upload}/parts/{i}?sha256={}", part.sha256),
                            &data,
                            stop,
                        ),
                    )
                    .await
                    .map_err(|_| {
                        failure(ErrorCode::LeaseExpired, "managed upload deadline elapsed")
                    })?;
                    if delivery
                        .as_ref()
                        .is_err_and(|error| error.category == Diagnostic::Cancelled)
                        && !self.stop.is_cancelled()
                    {
                        self.state
                            .lock()
                            .unwrap()
                            .snapshot
                            .fusion_upload_consent_cancellations += 1;
                        return Err(failure(
                            ErrorCode::Stopped,
                            "Fusion upload consent withdrawn",
                        ));
                    }
                    delivery?;
                }
                self.training_allowed()?;
                status = self
                    .remote
                    .post(
                        &format!("{upload}/complete"),
                        json!({"receipt":meta["receipt"],"telemetry":meta["telemetry"]}),
                        stop,
                    )
                    .await?;
                if self.inject_fault(FaultPoint::AfterCommit) {
                    return Ok(());
                }
            }
        }
        if matches!(
            status["status"].as_str(),
            Some("expired" | "stale" | "cancelled" | "rejected")
        ) {
            outbox.note_delivery(entry.key, DeliveryState::Expired, None, now_timestamp()?)?;
            return Ok(());
        }
        let ack = outbox.acknowledge_training(entry.key, &status, now_timestamp()?)?;
        let mut s = self.state.lock().unwrap();
        if entry.state != "accepted" && entry.state != "committed" {
            s.snapshot.accepted += 1;
        }
        if ack == ReceiptState::Committed && entry.state != "committed" {
            s.snapshot.committed += 1;
        }
        Ok(())
    }
}
