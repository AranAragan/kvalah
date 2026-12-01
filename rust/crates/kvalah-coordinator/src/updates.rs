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
            status(tx, &id, &device)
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
        let cas = self.cas.clone();
        let clock = self.clock.clone();
        self.write(move |tx| {
            let at=clock();
            let d=Device::get(tx,&device,false)?;
            let sid=d.check_session(session(&body))?;
            let u=Update::get(tx,&id,&device)?;
            if matches!(u.state.as_str(),"accepted"|"rejected"|"quarantined") {
                return Ok(Ok(status(tx,&id,&device)?));
            }
            if u.state!="uploaded" {return Err(err(ErrorCode::InvalidTransition,"upload payload before commit"));}
            let t=Task::get(tx,&u.task,&device)?;
            t.bind(tx,&u.task,sid,None)?;
            let (exp,idx,generation,state,experiment,tokens,parent):(String,u64,u64,String,String,u64,String)=tx.query_row(
                "SELECT a.experiment_id,a.round_idx,a.round_attempt,r.state,e.state,a.expected_tokens,r.parent_hash FROM assignments a
                    JOIN rounds r ON (a.experiment_id,a.round_idx,a.round_attempt)=(r.experiment_id,r.idx,r.attempt)
                    JOIN experiments e ON e.id=r.experiment_id WHERE a.id=?",
                [&t.assignment],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?))).map_err(sql_error)?;
            let reject=|code:ErrorCode,message:&'static str,quarantine:bool| ->Result<Result<Value>> {
                let status=if quarantine {"quarantined"} else {"rejected"};
                tx.execute("UPDATE updates SET state=?,reason=? WHERE update_id=?",params![status,code.name(),id]).map_err(sql_error)?;
                event(tx,at,("warn","update.refused"),(Some(&exp),Some(device.as_str()),Some(&u.task)),&json!({"reason":code}))?;
                Ok(Err(err(code,message)))
            };
            if t.current(at).is_err() {return reject(ErrorCode::LeaseExpired,"late update quarantined",true);}
            if !matches!(state.as_str(),"OPEN"|"COLLECTING") || !matches!(experiment.as_str(),"RUNNING"|"PAUSED") {
                return reject(ErrorCode::Stale,"round no longer accepts updates",true);
            }
            if u.meta["supervised_tokens"]!=tokens {return reject(ErrorCode::TokenMismatch,"update has unexpected token count",false);}
            if u.meta["steps"]!=t.manifest["local_steps"] {return reject(ErrorCode::InvalidSchema,"update did not finish all steps",false);}
            let mut base=Vec::new();
            let mut update=Vec::new();
            cas.download(artifact(tx,parent.parse()?)?,&mut base)?;
            cas.download(u.artifact,&mut update)?;
            let (norm,delta)=norms(&base,&update)?;
            if !(norm+delta).is_finite()||norm.max(delta)>1024.0_f64.powi(2) {
                return reject(ErrorCode::UpdateNormLimit,"adapter or update delta exceeds the numerical safety bound",false);
            }
            tx.execute("UPDATE updates SET state='accepted',accepted_at=?,norm=?,delta_norm=? WHERE update_id=?",
                params![at,norm.sqrt(),delta.sqrt(),id]).map_err(sql_error)?;
            tx.execute("UPDATE tasks SET state='accepted' WHERE task_id=?",[&u.task]).map_err(sql_error)?;
            tx.execute("UPDATE assignments SET state='accepted' WHERE id=?",[&t.assignment]).map_err(sql_error)?;
            tx.execute("UPDATE devices SET accepted_count=accepted_count+1,last_accepted_at=? WHERE id=?",
                params![at,device.as_str()]).map_err(sql_error)?;
            event(tx,at,("info","update.accepted"),(Some(&exp),Some(device.as_str()),Some(&u.task)),&json!({"tokens":tokens,"zero_delta":delta==0.0}))?;
            seal(tx,&exp,idx,generation,at)?;
            Ok(Ok(status(tx,&id,&device)?))
        }).await?
    }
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
