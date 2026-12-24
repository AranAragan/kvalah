use super::*;
use crate::{
    enrollment::{Device, sanitize_metrics},
    lease::{Task, session},
    plan::{artifact, seal, tensor_specs},
};
use kvalah_core::{DeviceId, SessionId, Sha256Digest};
use kvalah_protocol::tensors::{Layout, header_from_bytes, verify_file};
use kvalah_storage::{Artifact, ChunkPart, Chunks};
use serde_json::json;
use std::io::Cursor;

struct Update {
    task: String,
    artifact: Artifact,
    state: String,
    reason: Option<String>,
    meta: Value,
}
impl Update {
    fn get(tx: &Connection, id: &str, device: &DeviceId) -> Result<Self> {
        let (owner,task,payload,bytes,state,reason,meta):(String,String,String,u64,String,Option<String>,String)=tx.query_row(
            "SELECT device_id,task_id,payload_sha,bytes,state,reason,meta FROM updates WHERE update_id=?",[id],
            |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?))).map_err(sql_error)?;
        if owner != device.as_str() {
            return Err(err(ErrorCode::NotOwner, "update belongs to another device"));
        }
        Ok(Self {
            task,
            artifact: Artifact {
                sha256: payload.parse()?,
                bytes,
            },
            state,
            reason,
            meta: decode(&meta)?,
        })
    }
}

fn status(tx: &Connection, id: &str, device: &DeviceId) -> Result<Value> {
    let u = Update::get(tx, id, device)?;
    let t = Task::get(tx, &u.task, device)?;
    let (state,checkpoint):(String,Option<String>)=tx.query_row(
        "SELECT r.state,r.checkpoint_hash FROM round_reuse x JOIN assignments a ON a.id=x.assignment_id
          JOIN rounds r ON (r.experiment_id,r.idx,r.attempt)=(a.experiment_id,a.round_idx,a.round_attempt)
          WHERE x.update_id=?1 AND r.state='COMMITTED'
         UNION ALL SELECT r.state,r.checkpoint_hash FROM rounds r JOIN assignments a
          ON (r.experiment_id,r.idx,r.attempt)=(a.experiment_id,a.round_idx,a.round_attempt) WHERE a.id=?2
         LIMIT 1",params![id,t.assignment],|r|Ok((r.get(0)?,r.get(1)?))).map_err(sql_error)?;
    Ok(
        json!({"update_id":id,"task_id":u.task,"state":u.state,"reason":u.reason,"payload_sha256":u.artifact.sha256,
        "round":t.manifest["round"],"round_state":state,"round_checkpoint":checkpoint}),
    )
}

fn validate_update_bytes(bytes: &[u8], artifact: Artifact) -> Result<()> {
    if bytes.len() > MAX_UPDATE {
        return Err(err(ErrorCode::TooLarge, "update too large"));
    }
    if bytes.len() as u64 != artifact.bytes || sha256(bytes) != artifact.sha256 {
        return Err(err(
            ErrorCode::HashMismatch,
            "content does not match the declared digest",
        ));
    }
    verify_file(
        &mut Cursor::new(bytes),
        artifact.bytes,
        Layout::Legacy,
        Some(&tensor_specs(false)),
    )?;
    Ok(())
}

impl Coordinator {
    pub(crate) async fn declare_update(&self, device: DeviceId, body: Value) -> Result<Value> {
        let clock = self.clock.clone();
        self.write(move |tx| {
            let at=clock();
            let d=Device::get(tx,&device,false)?;
            let sid=d.check_session(session(&body))?;
            let task=body["task_id"].as_str().ok_or_else(||err(ErrorCode::NotFound,"task not found"))?;
            let t=Task::get(tx,task,&device)?;
            if body["lease_id"]!=t.lease {return Err(err(ErrorCode::Stale,"lease id does not match"));}
            let payload:Sha256Digest=body["payload_sha256"].as_str().ok_or_else(||err(ErrorCode::InvalidSchema,"payload_sha256 required"))?.parse()?;
            let size=body["bytes"].as_u64().filter(|n|*n>0&&*n<=kvalah_core::MAX_SAFE_INTEGER)
                .ok_or_else(||err(ErrorCode::InvalidSchema,"bytes required"))?;
            if size>MAX_UPDATE as u64 { return Err(err(ErrorCode::TooLarge,"update exceeds 8 MiB")); }
            if body["update_kind"]!="absolute_b" { return Err(err(ErrorCode::UnsupportedProtocol,"expected absolute_b update")); }
            let key=body["idempotency_key"].as_str().filter(|s|hex_width(s,64))
                .ok_or_else(||err(ErrorCode::InvalidSchema,"idempotency_key must be sha256 hex"))?;
            let prior=tx.query_row("SELECT update_id,task_id,device_id,payload_sha FROM updates WHERE idempotency_key=?",
                [key],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)))
                .optional().map_err(sql_error)?;
            if let Some((id,previous,worker,hash))=prior {
                if previous!=task||worker!=device.as_str(){return Err(err(ErrorCode::Conflict,"idempotency key belongs to another task"));}
                if hash!=payload.to_string(){return Err(err(ErrorCode::DuplicateDifferent,"same idempotency key with a different payload"));}
                return status(tx,&id,&device);
            }
            let existing=tx.query_row("SELECT update_id,payload_sha FROM updates WHERE task_id=? AND state IN ('accepted','uploaded','declared')
                ORDER BY created_at,update_id LIMIT 1",[task],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))
                .optional().map_err(sql_error)?;
            if let Some((id,hash))=existing {
                if hash!=payload.to_string(){return Err(err(ErrorCode::DuplicateDifferent,"task already has a different update"));}
                return status(tx,&id,&device);
            }
            for k in ["experiment_id","run_id","round","base_adapter_hash","schema_hash","config_hash","dataset_shard_hash","model_variant_id"] {
                if body.get(k)!=t.manifest.get(k){return Err(err(ErrorCode::Stale,"update metadata differs from task"));}
            }
            t.bind(tx,task,sid,None)?;
            if !matches!(t.state.as_str(),"leased"|"expired"|"void") { return Err(err(ErrorCode::Stale,"task no longer accepts new declarations")); }
            let id=hex_id::<10>("upd-")?;
            let meta=json!({"steps":body["steps"].as_u64(),"supervised_tokens":body["supervised_tokens"].as_u64(),
                "timing":sanitize_metrics(&body["timing"]),"runtime_version":text(&body["runtime_version"],60),
                "backend":text(&body["backend"],20),"self_reported":true});
            tx.execute("INSERT INTO updates(update_id,idempotency_key,task_id,device_id,payload_sha,bytes,state,meta,created_at)
                VALUES(?,?,?,?,?,?,'declared',?,?)",
                params![id,key,task,device.as_str(),payload.to_string(),size,record(&meta)?,at]).map_err(sql_error)?;
            status(tx,&id,&device)
        }).await
    }

    pub(crate) async fn update_status(&self, device: DeviceId, id: String) -> Result<Value> {
        self.read(move |tx| {
            Device::get(tx, &device, false)?;
            // A recovering Worker may only have its durable idempotency key.
            // Looking up the original update does not renew the upload lease.
            let update = if hex_width(&id, 64) {
                tx.query_row(
                    "SELECT update_id FROM updates WHERE idempotency_key=? AND device_id=?",
                    params![id, device.as_str()],
                    |row| row.get::<_, String>(0),
                )
                .map_err(sql_error)?
            } else {
                id
            };
            status(tx, &update, &device)
        })
        .await
    }

    async fn transfer_status(
        &self,
        device: DeviceId,
        id: String,
        requested: Option<String>,
    ) -> Result<(Value, SessionId, Artifact)> {
        self.read(move |tx| {
            let d = Device::get(tx, &device, false)?;
            let u = Update::get(tx, &id, &device)?;
            let sid = d.check_session(requested.as_deref())?;
            if u.state == "declared" {
                Task::get(tx, &u.task, &device)?.bind(tx, &u.task, sid, None)?;
            }
            Ok((status(tx, &id, &device)?, sid.parse()?, u.artifact))
        })
        .await
    }

    pub(crate) async fn put_content(
        &self,
        device: DeviceId,
        id: String,
        sid: Option<String>,
        bytes: Vec<u8>,
    ) -> Result<Value> {
        let (before, sid, part) = self
            .transfer_status(device.clone(), id.clone(), sid)
            .await?;
        if bytes.len() as u64 != part.bytes || sha256(&bytes) != part.sha256 {
            return Err(err(
                ErrorCode::HashMismatch,
                "content does not match the declared digest",
            ));
        }
        if before["state"] != "declared" {
            return Ok(before);
        }
        let checked = validate_update_bytes(&bytes, part);
        if let Err(e) = checked {
            self.reject_upload(device, id, sid, e.code).await?;
            return Err(e);
        }
        self.store
            .publish_coordinator(part, "update".into(), self.now(), Cursor::new(bytes))?
            .resolve()
            .await?;
        let at = self.now();
        self.write(move |tx| {
            let d = Device::get(tx, &device, false)?;
            let sid = d.check_session(Some(sid.as_str()))?;
            let u = Update::get(tx, &id, &device)?;
            if u.state == "declared" {
                let t = Task::get(tx, &u.task, &device)?;
                t.bind(tx, &u.task, sid, None)?;
                if matches!(t.state.as_str(), "cancelled" | "revoked") {
                    return Err(err(ErrorCode::Stale, "task is closed"));
                }
                tx.execute(
                    "UPDATE updates SET state='uploaded' WHERE update_id=?",
                    [&id],
                )
                .map_err(sql_error)?;
                event(
                    tx,
                    at,
                    ("info", "update.uploaded"),
                    (None, Some(device.as_str()), Some(&u.task)),
                    &json!({"bytes":part.bytes}),
                )?;
            }
            status(tx, &id, &device)
        })
        .await
    }

    async fn reject_upload(
        &self,
        device: DeviceId,
        id: String,
        sid: SessionId,
        code: ErrorCode,
    ) -> Result<()> {
        let at = self.now();
        self.write(move |tx| {
            let d = Device::get(tx, &device, false)?;
            let sid = d.check_session(Some(sid.as_str()))?;
            let u = Update::get(tx, &id, &device)?;
            if u.state == "declared" {
                Task::get(tx, &u.task, &device)?.bind(tx, &u.task, sid, None)?;
                tx.execute(
                    "UPDATE updates SET state='rejected',reason=? WHERE update_id=?",
                    params![code.name(), id],
                )
                .map_err(sql_error)?;
                event(
                    tx,
                    at,
                    ("warn", "update.rejected"),
                    (None, Some(device.as_str()), Some(&u.task)),
                    &json!({"reason":code}),
                )?;
            }
            Ok(())
        })
        .await
    }

    pub(crate) async fn begin_transfer(
        &self,
        device: DeviceId,
        id: String,
        body: Value,
    ) -> Result<Value> {
        let (before, sid, _) = self
            .transfer_status(
                device.clone(),
                id.clone(),
                session(&body).map(str::to_owned),
            )
            .await?;
        if before["state"] != "declared" {
            return Ok(before);
        }
        let size = body["chunk_bytes"]
            .as_u64()
            .ok_or_else(|| err(ErrorCode::InvalidSchema, "unsupported chunk size"))?;
        let progress = Chunks::new(self.store.clone())
            .begin(id, device, sid, self.active_time()?, size)?
            .resolve()
            .await?;
        merge(before, progress)
    }

    pub(crate) async fn put_part(
        &self,
        device: DeviceId,
        id: String,
        sid: Option<String>,
        index: u64,
        hash: Sha256Digest,
        data: Vec<u8>,
    ) -> Result<Value> {
        let (before, sid, _) = self
            .transfer_status(device.clone(), id.clone(), sid)
            .await?;
        if before["state"] != "declared" {
            return Ok(before);
        }
        let part = ChunkPart {
            id,
            device,
            session: sid,
            now: self.active_time()?,
            index,
            hash,
            data,
        };
        let progress = Chunks::new(self.store.clone()).put(part)?.resolve().await?;
        merge(before, progress)
    }

    pub(crate) async fn finish_transfer(
        &self,
        device: DeviceId,
        id: String,
        body: Value,
    ) -> Result<Value> {
        let (before, sid, _) = self
            .transfer_status(
                device.clone(),
                id.clone(),
                session(&body).map(str::to_owned),
            )
            .await?;
        if before["state"] != "declared" {
            return Ok(before);
        }
        let uploaded = Chunks::new(self.store.clone())
            .complete_with_schema(
                id.clone(),
                device.clone(),
                sid.clone(),
                self.active_time()?,
                tensor_specs(false),
            )?
            .resolve()
            .await
            .and_then(|r| r);
        if let Err(error) = uploaded {
            if matches!(error.code, ErrorCode::InvalidTensor | ErrorCode::Nonfinite) {
                self.reject_upload(device, id, sid, error.code).await?;
                return Err(error);
            }
            if error.code == ErrorCode::InvalidTransition {
                let observed = self.update_status(device.clone(), id.clone()).await?;
                if observed["state"] != "declared" {
                    return Ok(observed);
                }
            }
            return Err(error);
        }
        self.update_status(device, id).await
    }

    pub(crate) async fn commit_update(
        &self,
        device: DeviceId,
        id: String,
        body: Value,
    ) -> Result<Value> {
        self.commit_verified(device, id, body, verify_norms).await
    }

    async fn commit_verified(
        &self,
        device: DeviceId,
        id: String,
        body: Value,
        verify: impl FnOnce(&ReadCas, &Inputs) -> Result<(f64, f64)> + Send + 'static,
    ) -> Result<Value> {
        let key = CommitKey {
            device,
            id,
            session: session(&body).map(str::to_owned),
        };
        let snapshot = key.clone();
        let clock = self.clock.clone();
        let decision = self.read(move |db| snapshot.inspect(db, clock())).await?;
        let prepared = match decision {
            Decision::Complete(value) => return Ok(value),
            Decision::Refuse(_) => None,
            Decision::Verify(inputs) => {
                // Neither the SQLite actor nor a transaction is held across CAS I/O.
                // Keep the single verifier permit in the blocking task even on cancellation.
                let permit = self.update_verifier.clone().lock_owned().await;
                let cas = self.cas.clone();
                Some(
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        let measured = verify(&cas, &inputs)?;
                        Ok::<_, KvalahError>((inputs, measured))
                    })
                    .await
                    .map_err(|_| err(ErrorCode::Unavailable, "update verifier interrupted"))??,
                )
            }
        };
        let clock = self.clock.clone();
        self.write(move |tx| {
            let at = clock();
            // Re-read the authenticated session, lease, round and both immutable
            // artifact identities. No optimistic decision can authorize a commit.
            let current = match key.inspect(tx, at)? {
                Decision::Complete(value) => return Ok(Ok(value)),
                Decision::Refuse(reason) => return key.reject(tx, at, reason),
                Decision::Verify(inputs) => inputs,
            };
            let Some((verified, (norm, delta))) = prepared.filter(|(old, _)| old == &current)
            else {return Err(err(ErrorCode::Stale,"commit inputs changed during verification"));};
            if !(norm+delta).is_finite()||norm.max(delta)>1024.0_f64.powi(2) {
                return key.reject(tx, at, Refusal {
                    task:verified.task, experiment:verified.experiment,
                    code:ErrorCode::UpdateNormLimit,
                    message:"adapter or update delta exceeds the numerical safety bound",
                    quarantine:false,
                });
            }
            let Inputs { task, assignment, experiment, idx, generation, tokens, .. }=*verified;
            tx.execute("UPDATE updates SET state='accepted',accepted_at=?,norm=?,delta_norm=? WHERE update_id=?",
                params![at,norm.sqrt(),delta.sqrt(),key.id]).map_err(sql_error)?;
            tx.execute("UPDATE tasks SET state='accepted' WHERE task_id=?",[&task]).map_err(sql_error)?;
            tx.execute("UPDATE assignments SET state='accepted' WHERE id=?",[&assignment]).map_err(sql_error)?;
            tx.execute("UPDATE devices SET accepted_count=accepted_count+1,last_accepted_at=? WHERE id=?",
                params![at,key.device.as_str()]).map_err(sql_error)?;
            event(tx,at,("info","update.accepted"),(Some(&experiment),Some(key.device.as_str()),Some(&task)),&json!({"tokens":tokens,"zero_delta":delta==0.0}))?;
            seal(tx,&experiment,idx,generation,at)?;
            Ok(Ok(status(tx,&key.id,&key.device)?))
        }).await?
    }
}

#[derive(Clone)]
struct CommitKey {
    device: DeviceId,
    id: String,
    session: Option<String>,
}

#[derive(PartialEq)]
struct Inputs {
    task: String,
    lease: String,
    assignment: String,
    experiment: String,
    idx: u64,
    generation: u64,
    tokens: u64,
    manifest: Value,
    meta: Value,
    base: Artifact,
    update: Artifact,
}

struct Refusal {
    task: String,
    experiment: String,
    code: ErrorCode,
    message: &'static str,
    quarantine: bool,
}

enum Decision {
    Complete(Value),
    Refuse(Refusal),
    Verify(Box<Inputs>),
}

impl CommitKey {
    fn inspect(&self, tx: &Connection, at: u64) -> Result<Decision> {
        let device = Device::get(tx, &self.device, false)?;
        let sid = device.check_session(self.session.as_deref())?;
        let u = Update::get(tx, &self.id, &self.device)?;
        if matches!(u.state.as_str(), "accepted" | "rejected" | "quarantined") {
            return status(tx, &self.id, &self.device).map(Decision::Complete);
        }
        if u.state != "uploaded" {
            return Err(err(
                ErrorCode::InvalidTransition,
                "upload payload before commit",
            ));
        }
        let t = Task::get(tx, &u.task, &self.device)?;
        t.bind(tx, &u.task, sid, None)?;
        let (experiment,idx,generation,state,phase,tokens,parent):(String,u64,u64,String,String,u64,String)=tx.query_row(
            "SELECT a.experiment_id,a.round_idx,a.round_attempt,r.state,e.state,a.expected_tokens,r.parent_hash FROM assignments a
                JOIN rounds r ON (a.experiment_id,a.round_idx,a.round_attempt)=(r.experiment_id,r.idx,r.attempt)
                JOIN experiments e ON e.id=r.experiment_id WHERE a.id=?",
            [&t.assignment],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?))).map_err(sql_error)?;
        let refuse = |code, message, quarantine| {
            Ok(Decision::Refuse(Refusal {
                task: u.task.clone(),
                experiment: experiment.clone(),
                code,
                message,
                quarantine,
            }))
        };
        if t.current(at).is_err() {
            return refuse(ErrorCode::LeaseExpired, "late update quarantined", true);
        }
        if !matches!(state.as_str(), "OPEN" | "COLLECTING")
            || !matches!(phase.as_str(), "RUNNING" | "PAUSED")
        {
            return refuse(ErrorCode::Stale, "round no longer accepts updates", true);
        }
        if u.meta["supervised_tokens"] != tokens {
            return refuse(
                ErrorCode::TokenMismatch,
                "update has unexpected token count",
                false,
            );
        }
        if u.meta["steps"] != t.manifest["local_steps"] {
            return refuse(
                ErrorCode::InvalidSchema,
                "update did not finish all steps",
                false,
            );
        }
        Ok(Decision::Verify(Box::new(Inputs {
            task: u.task,
            lease: t.lease,
            assignment: t.assignment,
            experiment,
            idx,
            generation,
            tokens,
            manifest: t.manifest,
            meta: u.meta,
            base: artifact(tx, parent.parse()?)?,
            update: u.artifact,
        })))
    }

    fn reject(&self, tx: &Connection, at: u64, refusal: Refusal) -> Result<Result<Value>> {
        let Refusal {
            task,
            experiment,
            code,
            message,
            quarantine,
        } = refusal;
        let state = if quarantine {
            "quarantined"
        } else {
            "rejected"
        };
        tx.execute(
            "UPDATE updates SET state=?,reason=? WHERE update_id=?",
            params![state, code.name(), self.id],
        )
        .map_err(sql_error)?;
        event(
            tx,
            at,
            ("warn", "update.refused"),
            (Some(&experiment), Some(self.device.as_str()), Some(&task)),
            &json!({"reason":code}),
        )?;
        Ok(Err(err(code, message)))
    }
}

fn verify_norms(cas: &ReadCas, inputs: &Inputs) -> Result<(f64, f64)> {
    if inputs.base.bytes > MAX_UPDATE as u64 || inputs.update.bytes > MAX_UPDATE as u64 {
        return Err(err(ErrorCode::TooLarge, "adapter too large"));
    }
    let mut base = Vec::new();
    let mut update = Vec::new();
    cas.download(inputs.base, &mut base)?;
    cas.download(inputs.update, &mut update)?;
    norms(&base, &update)
}

fn merge(mut status: Value, progress: impl Serialize) -> Result<Value> {
    let other = serde_json::to_value(progress)
        .map_err(|_| err(ErrorCode::Internal, "cannot encode upload progress"))?;
    status
        .as_object_mut()
        .ok_or_else(|| err(ErrorCode::Internal, "invalid update state"))?
        .extend(
            other
                .as_object()
                .cloned()
                .ok_or_else(|| err(ErrorCode::Internal, "invalid upload progress"))?,
        );
    Ok(status)
}

fn norms(base: &[u8], update: &[u8]) -> Result<(f64, f64)> {
    let base_header = header_from_bytes(base, Layout::Legacy, MAX_UPDATE as u64)?;
    let candidate = header_from_bytes(update, Layout::Legacy, MAX_UPDATE as u64)?;
    let mut n = 0.0;
    let mut d = 0.0;
    for tensor in candidate.tensors {
        let parent = base_header
            .tensors
            .iter()
            .find(|s| s.name == tensor.name && s.shape == tensor.shape)
            .ok_or_else(|| {
                err(
                    ErrorCode::InvalidTensor,
                    "adapter shape or tensor name differs",
                )
            })?;
        let data = |b, start: u64, size: u64| -> Result<&[u8]> {
            let slice: &[u8] = b;
            slice
                .get(start as usize..(start + size) as usize)
                .ok_or_else(|| err(ErrorCode::InvalidTensor, "tensor exceeds payload"))
        };
        let new = data(update, tensor.start, tensor.bytes)?;
        let old = data(base, parent.start, parent.bytes)?;
        for (new, old) in new.as_chunks::<4>().0.iter().zip(old.as_chunks::<4>().0) {
            let a = f64::from(f32::from_le_bytes(*new));
            let delta = a - f64::from(f32::from_le_bytes(*old));
            n += a * a;
            d += delta * delta;
        }
    }
    Ok((n, d))
}

#[cfg(test)]
mod preparation_tests {
    use super::*;
    use kvalah_storage::Backend;
    use std::time::Duration;

    async fn fixture() -> (impl Send, Arc<Coordinator>, DeviceId) {
        let dir = kvalah_platform::private_tempdir().unwrap();
        let profile = Profile::create(&dir.path().join("commit"), Backend::Rust).unwrap();
        let app = Coordinator::open(profile, crate::tests::identity(), Arc::new(|| 500))
            .await
            .unwrap();
        let device: DeviceId = format!("dev-{}", "41".repeat(16)).parse().unwrap();
        let owner = device.clone();
        let public = crate::tests::identity().public;
        app.write(move |db| {
            db.execute("INSERT INTO devices(id,public_key,alias,state,created_at,session_id)
                VALUES(?,?,'lab','active',0,'session')",params![owner.as_str(),public]).map_err(sql_error)?;
            db.execute_batch("INSERT INTO experiments(id,run_id,name,config,config_hash,state,created_at)
                   VALUES('exp','run','lab','{}','hash','RUNNING',0);
               INSERT INTO assignments VALUES('a','exp',0,0,0,'rows','[]',17,'mask','leased');").map_err(sql_error)?;
            let parent=sha256(b"base").to_string();
            db.execute("INSERT INTO artifacts VALUES(?,'adapter',4,0)",[&parent]).map_err(sql_error)?;
            db.execute("INSERT INTO rounds(experiment_id,idx,attempt,state,parent_hash,opened_at,deadline_at)
                VALUES('exp',0,0,'OPEN',?,0,1000)",[&parent]).map_err(sql_error)?;
            db.execute("INSERT INTO tasks(task_id,lease_id,attempt,assignment_id,device_id,state,leased_at,lease_expires_at,manifest)
                VALUES('task','lease',0,'a',?,'leased',0,900,?)",
                params![owner.as_str(),json!({"round_deadline_at":1000,"local_steps":2}).to_string()]).map_err(sql_error)?;
            db.execute("INSERT INTO kvalah_coordinator_task_session_v1 VALUES('task','session')",[]).map_err(sql_error)?;
            db.execute("INSERT INTO updates(update_id,idempotency_key,task_id,device_id,payload_sha,bytes,state,meta,created_at)
                VALUES('update','key','task',?,?,4,'uploaded',?,0)",
                params![owner.as_str(),sha256(b"body").to_string(),json!({"steps":2,"supervised_tokens":17}).to_string()]).map_err(sql_error)?;
            Ok(())
        }).await.unwrap();
        (dir, app, device)
    }

    fn request() -> Value {
        json!({"session_id":"session"})
    }

    async fn observed(app: &Coordinator) -> (String, i64, i64) {
        app.read(|db| {
            db.query_row(
                "SELECT state,(SELECT sum(accepted_count) FROM devices),
            (SELECT count(*) FROM events WHERE code='update.accepted') FROM updates",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(sql_error)
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn accepted_update_can_be_recovered_by_key_without_an_upload_lease() {
        let (_dir, app, owner) = fixture().await;
        let other: DeviceId = format!("dev-{}", "42".repeat(16)).parse().unwrap();
        let other_id = other.clone();
        let key = sha256(b"journaled idempotency key").to_string();
        let stored = key.clone();
        let public = STANDARD.encode(SigningKey::from_bytes(&[42; 32]).verifying_key().as_bytes());
        app.write(move |db| {
            db.execute(
                "INSERT INTO devices(id,public_key,alias,state,created_at,session_id)
                VALUES(?,?,'other','active',0,'other-session')",
                params![other_id.as_str(), public],
            )
            .map_err(sql_error)?;
            db.execute(
                "UPDATE updates SET idempotency_key=?,state='accepted'",
                [stored],
            )
            .map_err(sql_error)?;
            db.execute("UPDATE tasks SET lease_expires_at=1", [])
                .map_err(sql_error)?;
            db.execute("UPDATE rounds SET state='SEALING'", [])
                .map_err(sql_error)?;
            Ok(())
        })
        .await
        .unwrap();
        let before = observed(&app).await;
        let recovered = app.update_status(owner.clone(), key.clone()).await.unwrap();
        assert_eq!(recovered["update_id"], "update");
        assert_eq!(recovered["task_id"], "task");
        assert_eq!(recovered["payload_sha256"], sha256(b"body").to_string());
        assert_eq!(recovered["state"], "accepted");
        assert_eq!(recovered["round_state"], "SEALING");
        assert_eq!(
            app.update_status(owner, "update".into()).await.unwrap(),
            recovered
        );
        assert_eq!(
            app.update_status(other, key).await.unwrap_err().code,
            ErrorCode::NotFound
        );
        assert_eq!(observed(&app).await, before);
    }

    type Probe = (
        tokio::task::JoinHandle<Result<Value>>,
        std::sync::mpsc::Sender<()>,
    );

    async fn slow(app: Arc<Coordinator>, device: DeviceId) -> Probe {
        let (ready, entered) = tokio::sync::oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        let job = tokio::spawn(async move {
            app.commit_verified(device, "update".into(), request(), move |_, _| {
                ready.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(10)).unwrap();
                Ok((1.0, 0.0))
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered)
            .await
            .unwrap()
            .unwrap();
        (job, resume)
    }

    #[tokio::test]
    async fn slow_verification_allows_writer_and_reader_but_rejects_swapped_bytes() {
        let (_dir, app, device) = fixture().await;
        let (job, resume) = slow(app.clone(), device).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            app.write(|db| {
                db.execute(
                    "UPDATE updates SET payload_sha=?",
                    [sha256(b"next").to_string()],
                )
                .map_err(sql_error)
            })
            .await
            .unwrap();
            assert_eq!(observed(&app).await, ("uploaded".into(), 0, 0));
        })
        .await
        .unwrap();
        resume.send(()).unwrap();
        assert_eq!(job.await.unwrap().unwrap_err().code, ErrorCode::Stale);
        assert_eq!(observed(&app).await, ("uploaded".into(), 0, 0));
    }

    #[tokio::test]
    async fn rechecks_lease_and_replays_final_status_without_reopening_cas() {
        let (_dir, app, device) = fixture().await;
        let (job, resume) = slow(app.clone(), device.clone()).await;
        app.write(|db| {
            db.execute("UPDATE tasks SET lease_expires_at=500", [])
                .map_err(sql_error)
        })
        .await
        .unwrap();
        resume.send(()).unwrap();
        assert_eq!(
            job.await.unwrap().unwrap_err().code,
            ErrorCode::LeaseExpired
        );
        let replay = app
            .commit_update(device, "update".into(), request())
            .await
            .unwrap();
        assert_eq!(replay["state"], "quarantined");
        assert_eq!(observed(&app).await, ("quarantined".into(), 0, 0));
    }

    #[tokio::test]
    async fn cancelled_verifier_retains_its_permit_and_cannot_commit() {
        let (_dir, app, device) = fixture().await;
        let (job, resume) = slow(app.clone(), device).await;
        job.abort();
        assert!(job.await.unwrap_err().is_cancelled());
        assert!(app.update_verifier.try_lock().is_err());
        resume.send(()).unwrap();
        let _finished = tokio::time::timeout(Duration::from_secs(3), app.update_verifier.lock())
            .await
            .unwrap();
        assert_eq!(observed(&app).await, ("uploaded".into(), 0, 0));
    }

    #[tokio::test]
    async fn missing_object_and_seal_failure_leave_no_partial_acceptance() {
        let (_dir, app, device) = fixture().await;
        // The real verifier must reject the absent parent.
        assert!(
            app.commit_update(device.clone(), "update".into(), request())
                .await
                .is_err()
        );
        assert_eq!(observed(&app).await, ("uploaded".into(), 0, 0));
        // A valid measurement reaches seal, but the fixture deliberately has no plan.
        assert!(
            app.commit_verified(device, "update".into(), request(), |_, _| Ok((1.0, 0.0)))
                .await
                .is_err()
        );
        assert_eq!(observed(&app).await, ("uploaded".into(), 0, 0));
    }
    #[tokio::test]
    async fn full_database_rolls_back_acceptance_and_permits_retry() {
        let (_dir, app, device) = fixture().await;
        app.write(|db| {
            db.execute_batch(
                "CREATE TRIGGER full_db AFTER UPDATE OF accepted_count ON devices
                BEGIN INSERT INTO audit_log(ts,actor,action,details)
                VALUES(1,'admin','full',zeroblob(1048576)); END;",
            )
            .map_err(sql_error)?;
            let pages: u32 = db
                .pragma_query_value(None, "page_count", |row| row.get(0))
                .map_err(sql_error)?;
            db.pragma_update(None, "max_page_count", pages)
                .map_err(sql_error)
        })
        .await
        .unwrap();
        let error = app
            .commit_verified(device.clone(), "update".into(), request(), |_, _| {
                Ok((1.0, 0.0))
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::DiskSpace);
        assert_eq!(observed(&app).await, ("uploaded".into(), 0, 0));
        app.write(|db| {
            db.pragma_update(None, "max_page_count", 10000)
                .map_err(sql_error)?;
            db.execute_batch("DROP TRIGGER full_db").map_err(sql_error)
        })
        .await
        .unwrap();
        let refused = app
            .commit_verified(device, "update".into(), request(), |_, _| {
                Ok((f64::INFINITY, 0.0))
            })
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::UpdateNormLimit);
        assert_eq!(observed(&app).await, ("rejected".into(), 0, 0));
    }

    #[tokio::test]
    async fn concurrent_session_change_prevents_delayed_acceptance() {
        let (_dir, app, device) = fixture().await;
        let (job, resume) = slow(app.clone(), device).await;
        app.write(|db| {
            db.execute("UPDATE devices SET session_id='another'", [])
                .map_err(sql_error)
        })
        .await
        .unwrap();
        resume.send(()).unwrap();
        assert_eq!(
            job.await.unwrap().unwrap_err().code,
            ErrorCode::SessionSuperseded
        );
        assert_eq!(observed(&app).await, ("uploaded".into(), 0, 0));
    }

    #[tokio::test]
    async fn wrong_digest_never_enters_uploaded_artifacts() {
        let (_dir, app, device) = fixture().await;
        let claimed = Artifact {
            sha256: sha256(b"body"),
            bytes: 4,
        };
        let error = app
            .store
            .publish_coordinator(
                claimed,
                "update".into(),
                app.now(),
                Cursor::new(b"fake".to_vec()),
            )
            .unwrap()
            .resolve()
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::HashMismatch);
        assert!(app.cas.open_verified(claimed).is_err());
        assert!(
            app.commit_update(device, "update".into(), request())
                .await
                .is_err()
        );
        assert_eq!(observed(&app).await, ("uploaded".into(), 0, 0));
    }
}
