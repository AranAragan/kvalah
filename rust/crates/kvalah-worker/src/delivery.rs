use crate::{
    FaultPoint, Result, TransferMode, Worker,
    execution::{Lease, now_timestamp},
    failure,
    task::{ARTIFACT_LIMIT, Task},
};
use kvalah_core::{ErrorCode, Sha256Digest};
use kvalah_protocol::hash::sha256;
use kvalah_storage::DeliveryState;
use serde_json::{Value, json};
use std::{collections::BTreeSet, io::Read, sync::atomic::Ordering};

pub(crate) struct Record {
    pub task: Task,
    key: Sha256Digest,
    document: Value,
    payload: Sha256Digest,
}

impl Record {
    fn id(&self) -> Result<Option<&str>> {
        match &self.document["update_id"] {
            Value::Null => Ok(None),
            Value::String(id) if valid_id(id) => Ok(Some(id)),
            _ => Err(failure(ErrorCode::InvalidSchema, "invalid saved update ID")),
        }
    }

    fn state(&self) -> Result<&str> {
        self.document["state"]
            .as_str()
            .ok_or_else(|| failure(ErrorCode::InvalidSchema, "missing outbox state"))
    }

    fn validate(&self, response: &Value) -> Result<()> {
        let id = response["update_id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or_else(|| failure(ErrorCode::InvalidSchema, "invalid remote update ID"))?;
        if self.id()?.is_some_and(|prior| prior != id)
            || response["task_id"] != self.task.manifest.task_id.as_str()
            || response["payload_sha256"] != self.payload.to_string()
        {
            return Err(failure(
                ErrorCode::HashMismatch,
                "update status differs from the durable entry",
            ));
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    id.len() <= 128
        && id.starts_with("upd-")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn delivery_state(response: &Value) -> Result<DeliveryState> {
    use DeliveryState::*;
    match response["state"].as_str() {
        Some("declared") => Ok(Declared),
        Some("uploaded") => Ok(Uploaded),
        Some("accepted") if response["round_state"] == "COMMITTED" => Ok(Committed),
        Some("accepted") => Ok(Accepted),
        Some("rejected") => Ok(Rejected),
        Some("quarantined") => Ok(Quarantined),
        _ => Err(failure(
            ErrorCode::InvalidTransition,
            "unknown legacy update state",
        )),
    }
}

impl Worker {
    pub(crate) fn delivery_record(&self, key: Sha256Digest) -> Result<Record> {
        let document: Value = serde_json::from_slice(&self.store.outbox.record(key)?)
            .map_err(|_| failure(ErrorCode::InvalidSchema, "invalid local outbox record"))?;
        let signature = document["signature"]
            .as_str()
            .ok_or_else(|| failure(ErrorCode::BadSignature, "unsigned outbox task"))?;
        let task = Task::verify(
            document["task"].clone(),
            signature,
            &self.link.project,
            &self.link.device,
            &self.link.coordinator_key,
        )?;
        let payload = serde_json::from_value(document["payload_sha256"].clone())
            .map_err(|_| failure(ErrorCode::InvalidSchema, "invalid saved payload digest"))?;
        if document["meta"]["steps"] != task.fields.local_steps
            || document["meta"]["supervised_tokens"]
                != task.manifest.expected_supervised_tokens.get()
            || document["meta"]["backend"] != "mock"
        {
            return Err(failure(
                ErrorCode::TokenMismatch,
                "local metadata differs from the signed assignment",
            ));
        }
        Ok(Record {
            task,
            key,
            document,
            payload,
        })
    }

    pub(crate) async fn reconcile(&self) -> Result<()> {
        for entry in self.store.outbox.recoverable()? {
            if self.stop.is_cancelled() {
                break;
            }
            let record = self.delivery_record(entry.key)?;
            self.deliver(record, None).await?;
        }
        Ok(())
    }

    fn record_status(&self, record: &Record, reply: &Value) -> Result<DeliveryState> {
        record.validate(reply)?;
        let state = delivery_state(reply)?;
        self.store
            .outbox
            .note_delivery(record.key, state, Some(reply), now_timestamp()?)?;
        if matches!(state, DeliveryState::Accepted | DeliveryState::Committed) {
            let mut snapshot = self.state.lock().unwrap();
            if state == DeliveryState::Accepted {
                snapshot.pending_round_ack.get_or_insert(record.key);
            } else if snapshot.pending_round_ack == Some(record.key) {
                snapshot.pending_round_ack = None;
            }
            if !matches!(record.state()?, "accepted" | "acked" | "committed") {
                snapshot.snapshot.accepted += 1;
            }
            if state == DeliveryState::Committed && record.state()? != "committed" {
                snapshot.snapshot.committed += 1;
            }
        }
        Ok(state)
    }

    /// A task-claim Retry-After does not apply to an accepted update's
    /// independent status resource. Never dispatch, renew or upload here.
    pub(super) async fn refresh_round_ack(&self, key: Sha256Digest) -> Result<()> {
        let record = self.delivery_record(key)?;
        if !matches!(record.state()?, "accepted" | "acked") {
            return Ok(());
        }
        let id = record
            .id()?
            .ok_or_else(|| failure(ErrorCode::InvalidSchema, "missing accepted update ID"))?;
        let status = self
            .remote
            .get(&format!("/v2/updates/{id}/status"), &self.stop)
            .await?;
        self.record_status(&record, &status)?;
        Ok(())
    }

    pub(crate) async fn deliver(&self, record: Record, active: Option<&Lease>) -> Result<()> {
        // A prior commit can be acknowledged after lease expiry. This read
        // authenticates the device but does not grant a new upload permission.
        let saved_id = record.id()?;
        let locator = saved_id
            .map(str::to_owned)
            .or_else(|| active.is_none().then(|| record.key.to_string()));
        let mut old_status = None;
        if let Some(locator) = locator {
            let status = self
                .remote
                .get(&format!("/v2/updates/{locator}/status"), &self.stop)
                .await;
            match status {
                Ok(reply) => {
                    let state = self.record_status(&record, &reply)?;
                    if !matches!(state, DeliveryState::Declared | DeliveryState::Uploaded) {
                        return Ok(());
                    }
                    old_status = Some(reply);
                }
                // Older Coordinators only resolve the remote update ID.
                Err(error) if saved_id.is_none() && error.code == "NOT_FOUND" => {}
                Err(error) => return Err(error.into()),
            }
        }
        if old_status.is_none() && record.state()? == "awaiting_ack" {
            return Err(failure(
                ErrorCode::Unavailable,
                "awaiting the accepted update status",
            ));
        }
        if let Some(lease) = active {
            lease.uploading();
            self.renew_task(&record.task, lease).await?;
            return self.send_update(&record, old_status, lease).await;
        }
        let lease = Lease::new(&record.task, self);
        lease.uploading();
        if let Err(error) = self.renew_task(&record.task, &lease).await {
            if error.code() == "LEASE_EXPIRED" {
                if let Some(id) = old_status
                    .as_ref()
                    .and_then(|reply| reply["update_id"].as_str())
                {
                    let latest = self
                        .remote
                        .get(&format!("/v2/updates/{id}/status"), &self.stop)
                        .await?;
                    let observed = self.record_status(&record, &latest)?;
                    if !matches!(observed, DeliveryState::Declared | DeliveryState::Uploaded) {
                        return Ok(());
                    }
                }
                self.store.outbox.note_delivery(
                    record.key,
                    DeliveryState::Expired,
                    None,
                    now_timestamp()?,
                )?;
                return Ok(());
            }
            return Err(error);
        }
        let (result, ()) = tokio::join!(
            async {
                let result = self.send_update(&record, old_status, &lease).await;
                lease.stop.cancel();
                result
            },
            self.keep_lease(&record.task, &lease),
        );
        result
    }

    async fn send_update(
        &self,
        record: &Record,
        prior: Option<Value>,
        lease: &Lease,
    ) -> Result<()> {
        lease.check(self)?;
        let session = self.session()?;
        self.phase("UPLOADING", Some(record.task.manifest.task_id.to_string()));
        let mut reply = match prior {
            Some(reply) => reply,
            None => {
                self.remote
                    .post(
                        "/v2/updates",
                        record.task.declaration(&record.document, session.as_str()),
                        &lease.stop,
                    )
                    .await?
            }
        };
        let mut state = delivery_state(&reply)?;
        record.validate(&reply)?;
        if state == DeliveryState::Declared {
            self.record_status(record, &reply)?;
            let key = reply["update_id"]
                .as_str()
                .expect("verified update ID")
                .to_owned();
            let body = self.store.outbox.bytes(record.key)?;
            let mut payload = Vec::new();
            body.take(ARTIFACT_LIMIT + 1)
                .read_to_end(&mut payload)
                .map_err(|_| failure(ErrorCode::DiskSpace, "could not read saved result"))?;
            if payload.len() as u64 > ARTIFACT_LIMIT || sha256(&payload) != record.payload {
                return Err(failure(ErrorCode::HashMismatch, "invalid saved payload"));
            }
            if matches!(self.config.transfer_mode, TransferMode::Auto)
                && self.remote.chunked.load(Ordering::Acquire)
            {
                reply = self.chunked(record, &key, &payload, lease).await?;
            } else {
                self.authorize_transfer(payload.len() as u64).await?;
                lease.check(self)?;
                reply = self
                    .remote
                    .upload(
                        &format!("/v2/updates/{key}/content?session_id={session}"),
                        &payload,
                        &lease.stop,
                    )
                    .await?;
                self.state.lock().unwrap().snapshot.full_uploads += 1;
            }
            record.validate(&reply)?;
            state = delivery_state(&reply)?;
        }
        if state == DeliveryState::Uploaded {
            self.record_status(record, &reply)?;
            lease.check(self)?;
            self.store.outbox.note_delivery(
                record.key,
                DeliveryState::AwaitingAck,
                None,
                now_timestamp()?,
            )?;
            let id = reply["update_id"].as_str().expect("verified update ID");
            let session = self.session()?;
            reply = self
                .remote
                .post(
                    &format!("/v2/updates/{id}/commit"),
                    json!({"session_id":session}),
                    &lease.stop,
                )
                .await?;
            if self.inject_fault(FaultPoint::AfterCommit) {
                return Ok(());
            }
        }
        let final_state = self.record_status(record, &reply)?;
        if matches!(
            final_state,
            DeliveryState::Declared | DeliveryState::Uploaded
        ) {
            return Err(failure(
                ErrorCode::InvalidTransition,
                "Coordinator did not finish the update",
            ));
        }
        Ok(())
    }

    async fn chunked(
        &self,
        record: &Record,
        id: &str,
        payload: &[u8],
        lease: &Lease,
    ) -> Result<Value> {
        let session = self.session()?;
        let path = format!("/v2/updates/{id}");
        let request = json!({"session_id":session,"chunk_bytes":262144});
        let opened = self
            .remote
            .post(
                &format!("{path}/transfer/begin"),
                request.clone(),
                &lease.stop,
            )
            .await?;
        record.validate(&opened)?;
        if opened["state"] != "declared" {
            return Ok(opened);
        }
        let chunk = opened["chunk_bytes"]
            .as_u64()
            .filter(|n| matches!(*n, 262144 | 524288 | 1048576 | 2097152 | 4194304))
            .ok_or_else(|| failure(ErrorCode::InvalidSchema, "invalid resumed chunk size"))?
            as usize;
        let count = payload.len().div_ceil(chunk);
        let indexes = |key: &str| -> Option<BTreeSet<usize>> {
            let list = opened[key].as_array()?;
            let values: BTreeSet<_> = list
                .iter()
                .map(|v| {
                    v.as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|n| *n < count)
                })
                .collect::<Option<_>>()?;
            (values.len() == list.len()).then_some(values)
        };
        let (Some(received), Some(missing)) = (indexes("received"), indexes("missing")) else {
            return Err(failure(
                ErrorCode::InvalidSchema,
                "invalid resumed chunk indexes",
            ));
        };
        if received.len() + missing.len() != count || !received.is_disjoint(&missing) {
            return Err(failure(
                ErrorCode::InvalidSchema,
                "inconsistent resumed chunk indexes",
            ));
        }
        for index in missing {
            let part = &payload[index * chunk..((index + 1) * chunk).min(payload.len())];
            self.authorize_transfer(part.len() as u64).await?;
            lease.check(self)?;
            let hash = sha256(part);
            let target = format!("{path}/parts/{index}?sha256={hash}&session_id={session}");
            let reply = self.remote.upload(&target, part, &lease.stop).await?;
            record.validate(&reply)?;
            self.state.lock().unwrap().snapshot.chunks += 1;
            if self.inject_fault(FaultPoint::AfterPart) {
                return Err(failure(
                    ErrorCode::Stopped,
                    "interrupted after a durable upload part",
                ));
            }
            if reply["state"] != "declared" {
                return Ok(reply);
            }
        }
        lease.check(self)?;
        Ok(self
            .remote
            .post(&format!("{path}/transfer/complete"), request, &lease.stop)
            .await?)
    }
}
