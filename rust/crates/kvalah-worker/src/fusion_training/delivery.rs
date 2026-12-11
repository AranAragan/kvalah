use super::*;
use crate::{FaultPoint, execution::now_timestamp};
use kvalah_core::Timestamp;
use kvalah_fusion::training_evidence::verify_receipt;
use kvalah_storage::{DeliveryState, OutboxEntry, ReceiptState};
use kvalah_transport::{CancellationToken, Diagnostic};
use std::{collections::BTreeSet, future::Future, io::Cursor, sync::Arc, time::Duration};
use tokio::time::{Instant, timeout_at};

struct UploadWindow {
    end: Instant,
    signed_end: u64,
}

fn expired() -> crate::WorkerError {
    failure(ErrorCode::LeaseExpired, "managed upload deadline elapsed")
}

impl UploadWindow {
    fn new(signed_end: u64, server_now: u64) -> Result<Self> {
        let end = Instant::now()
            .checked_add(Duration::from_millis(signed_end.saturating_sub(server_now)))
            .ok_or_else(invalid)?;
        Ok(Self { end, signed_end })
    }

    fn remaining(&self, server_now: u64) -> Result<Duration> {
        let left = self
            .end
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(
                self.signed_end.saturating_sub(server_now),
            ));
        if left.is_zero() {
            Err(expired())
        } else {
            Ok(left)
        }
    }

    async fn wait<T>(&self, server_now: u64, work: impl Future<Output = T>) -> Result<T> {
        let start = Instant::now();
        let left = self.remaining(server_now)?;
        timeout_at(start + left, work).await.map_err(|_| expired())
    }
}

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
            // Anchor the signed round limit once. The ordinary compute lease
            // can expire during permitted delivery, but it cannot extend this limit.
            let window =
                UploadWindow::new(field(&manifest["round_deadline_at"])?, self.remote.now())?;
            let events = meta["step_events"].as_array().ok_or_else(invalid)?;
            for batch in events.chunks(32) {
                self.training_allowed()?;
                let renewed = window
                    .wait(
                        self.remote.now(),
                        self.remote.post(
                            &format!("{base}/renew"),
                            json!({"delivery":true,"phase":"UPLOADING",
                    "step":manifest["training"]["local_steps"],"step_events":batch}),
                            stop,
                        ),
                    )
                    .await??;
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
            // Records created before automatic layout selection may already have
            // a registered 4 MiB descriptor. Keep their original geometry on replay.
            let recorded = field::<Option<StreamLayout>>(&meta["upload_layout"])?;
            let files = self.store.training_outbox()?;
            let key = entry.key;
            let (mut file, layout) = window
                .wait(
                    self.remote.now(),
                    tokio::task::spawn_blocking(move || {
                        let mut file = files.bytes(key)?;
                        let layout = match recorded {
                            Some(layout) => layout,
                            None => StreamLayout::index(&mut file, ARTIFACT_LIMIT)?,
                        };
                        Ok::<_, kvalah_core::KvalahError>((file, layout))
                    }),
                )
                .await?
                .map_err(|_| failure(ErrorCode::DiskSpace, "outbox layout read stopped"))??;
            layout.validate()?;
            if layout.sha256 != entry.payload_sha256 || layout.bytes != entry.bytes {
                return Err(failure(ErrorCode::HashMismatch, "managed update changed"));
            }
            let upload = format!("{base}/upload");
            let begin = window
                .wait(
                    self.remote.now(),
                    self.remote.post(
                        &format!("{upload}/begin"),
                        json!({"artifact":layout,"tokens":tokens}),
                        stop,
                    ),
                )
                .await??;
            if begin["receipt"].is_object() {
                status = begin["receipt"].clone();
            } else {
                let missing: Vec<usize> = field(&begin["missing"])?;
                let mut seen = BTreeSet::new();
                let layout = Arc::new(layout);
                for i in missing {
                    let part = layout
                        .parts
                        .get(i)
                        .filter(|_| seen.insert(i))
                        .ok_or_else(invalid)?;
                    self.training_allowed()?;
                    let fits = || -> Result<()> {
                        self.remote.check_upload_window(
                            part.bytes as usize,
                            window.remaining(self.remote.now())?,
                        )?;
                        Ok(())
                    };
                    fits()?;
                    let source = layout.clone();
                    let read = window
                        .wait(
                            self.remote.now(),
                            tokio::task::spawn_blocking(move || {
                                let bytes = source.read_part(&mut file, i)?;
                                Ok::<_, kvalah_core::KvalahError>((file, bytes))
                            }),
                        )
                        .await?
                        .map_err(|_| failure(ErrorCode::DiskSpace, "outbox read stopped"))??;
                    let (next_file, data) = read;
                    file = next_file;
                    fits()?;
                    self.allow_transfer(part.bytes)?;
                    let now = wire::wall_ms();
                    let limit = self.traffic_capacity(&self.state.lock().unwrap());
                    let at = Instant::now();
                    let before = (at + window.remaining(self.remote.now())?)
                        .checked_sub(self.remote.minimum_upload_duration(data.len()))
                        .ok_or_else(expired)?;
                    let (key, used) = self
                        .store
                        .reserve_upload(
                            part.bytes,
                            Timestamp::try_from(now)?,
                            limit,
                            before.into_std(),
                            stop.clone(),
                        )
                        .await?;
                    self.charged_payload_bytes.store(used, Ordering::Release);
                    self.traffic_day.store(now / 86_400_000, Ordering::Release);
                    // Only refund when no transport attempt has taken place.
                    // An ACK lost after dispatch must retain the original debit.
                    let pre_send = fits().and_then(|()| match self.training_allowed() {
                        Err(e) if e.code() == "TRAFFIC_CAP" => Ok(()),
                        result => result,
                    });
                    if let Err(error) = pre_send {
                        let used = self.store.refund_unsent_upload(key, part.bytes).await?;
                        self.charged_payload_bytes.store(used, Ordering::Release);
                        return Err(error);
                    }
                    let delivery = window
                        .wait(
                            self.remote.now(),
                            self.remote.upload_managed_part(
                                &format!("{upload}/parts/{i}?sha256={}", part.sha256),
                                &data,
                                stop,
                            ),
                        )
                        .await?;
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
                status = window
                    .wait(
                        self.remote.now(),
                        self.remote.post(
                            &format!("{upload}/complete"),
                            json!({"receipt":meta["receipt"],"telemetry":meta["telemetry"]}),
                            stop,
                        ),
                    )
                    .await??;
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
            let terminal = if status["status"] == "cancelled" {
                "cancelled"
            } else {
                "failed"
            };
            Self::research_terminal(
                &mut self.state.lock().unwrap().snapshot,
                id.as_str(),
                terminal,
            );
            return Ok(());
        }
        let ack = outbox.acknowledge_training(entry.key, &status, now_timestamp()?)?;
        let mut s = self.state.lock().unwrap();
        if entry.state != "accepted" && entry.state != "committed" {
            s.snapshot.accepted += 1;
        }
        if ack == ReceiptState::Committed && entry.state != "committed" {
            s.snapshot.committed += 1;
            Self::research_terminal(&mut s.snapshot, id.as_str(), "succeeded");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvalah_transport::{
        Client, Limits,
        traffic::{Pacing, TrafficController},
    };
    use tokio::time::{advance, sleep};

    #[tokio::test(start_paused = true)]
    async fn preparation_reduces_the_same_signed_upload_window() {
        let client = Client::new_with_traffic(
            "https://127.0.0.1",
            &"00".repeat(32),
            Limits::default(),
            Some(TrafficController::new(64_000, Pacing::Adaptive).unwrap()),
        )
        .unwrap();
        let window = UploadWindow::new(8_000, 5_000).unwrap();
        assert!(
            client
                .check_upload_window(16 << 10, true, window.remaining(5_000).unwrap())
                .is_ok()
        );
        advance(Duration::from_secs(1)).await;
        let remaining = window.remaining(4_000).unwrap();
        assert_eq!(remaining, Duration::from_secs(2));
        assert_eq!(
            client
                .check_upload_window(16 << 10, true, remaining)
                .unwrap_err()
                .code,
            "RESOURCE_POLICY_BLOCKED"
        );
        let error = window
            .wait(4_000, sleep(Duration::from_secs(3)))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "LEASE_EXPIRED");
        assert!(window.remaining(4_000).is_err());
    }
}
