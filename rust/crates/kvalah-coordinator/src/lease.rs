use super::*;
use crate::{
    enrollment::{Device, backend},
    plan::{ExperimentPlan, artifact, expire, get_plan, schema_digest},
};
use kvalah_core::{DeviceId, Sha256Digest};
use kvalah_protocol::dto::Registration;
use kvalah_scheduler::{DeviceSnapshot, MemoryPressure, Requirement, Workload, admit};
use serde_json::json;

pub(crate) struct Task {
    pub assignment: String,
    pub lease: String,
    pub state: String,
    pub expires: u64,
    pub deadline: u64,
    pub manifest: Value,
}

impl Task {
    pub fn get(tx: &Connection, id: &str, device: &DeviceId) -> Result<Self> {
        let (owner,assignment,lease,state,expires,manifest):(String,String,String,String,u64,String)=tx.query_row(
            "SELECT t.device_id,t.assignment_id,t.lease_id,t.state,t.lease_expires_at,t.manifest FROM tasks t
             JOIN kvalah_coordinator_task_session_v1 b USING(task_id) WHERE t.task_id=?",
            [id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).map_err(sql_error)?;
        if owner != device.as_str() {
            return Err(err(ErrorCode::NotOwner, "task belongs to another device"));
        }
        let manifest: Value = decode(&manifest)?;
        let deadline = manifest["round_deadline_at"]
            .as_u64()
            .ok_or_else(|| err(ErrorCode::HashMismatch, "invalid saved task deadline"))?;
        Ok(Self {
            assignment,
            lease,
            state,
            expires,
            deadline,
            manifest,
        })
    }

    pub fn bind(&self, db: &Connection, id: &str, sid: &str, lease: Option<&str>) -> Result<()> {
        if let Some(lease) = lease
            && self.lease != lease
        {
            return Err(err(ErrorCode::Stale, "lease id does not match"));
        }
        let current: String = db
            .query_row(
                "SELECT session_id FROM kvalah_coordinator_task_session_v1 WHERE task_id=?",
                [id],
                |r| r.get(0),
            )
            .map_err(sql_error)?;
        if current != sid {
            return Err(err(
                ErrorCode::SessionSuperseded,
                "task belongs to a superseded session",
            ));
        }
        Ok(())
    }

    pub fn current(&self, at: u64) -> Result<()> {
        if self.state != "leased" || self.expires.min(self.deadline) <= at {
            return Err(err(ErrorCode::LeaseExpired, "lease expired"));
        }
        Ok(())
    }
}

fn no_task(reason: &str, retry: u64) -> Value {
    json!({"task":null,"reason":reason,"retry_after_s":retry})
}

pub(crate) fn session(input: &Value) -> Option<&str> {
    input["session_id"].as_str()
}

fn compatible(plan: &ExperimentPlan, d: &Device) -> bool {
    backend(&d.caps) == Some(plan.variant.backend())
        && d.caps["variants"].as_array().is_some_and(|variants| {
            variants.iter().any(|v| {
                v["profile_id"] == plan.variant.profile()
                    && v["variant_id"] == plan.variant.variant()
                    && v["files_digest"] == json!(plan.model_digest)
            })
        })
}

fn snapshot(d: &Device) -> DeviceSnapshot {
    let budget = |name: &str| {
        d.metrics[name]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|v| v as u64)
    };
    let cap = |name: &str| d.caps[name].as_u64().and_then(|v| v.try_into().ok());
    let eligible = d.status["eligible"] == true;
    DeviceSnapshot {
        approved: true,
        drained: d.status["drain"] == true,
        consent: eligible,
        allowed_workloads: vec![Workload::Training],
        heartbeat_at: d.heartbeat,
        transport_age_ms: budget("fusion_transport_age_ms"),
        backend: backend(&d.caps),
        runtime: serde_json::from_value(d.caps["runtime_check"]["evidence"]["fingerprint"].clone())
            .ok(),
        runtime_observed_at: d.caps["runtime_check"]["checked_at"].as_u64(),
        model: None,
        calibration_key: None,
        preflight_ok: d.caps["preflight_ok"] == true,
        preflight_context: cap("preflight_max_length"),
        ram_sample_age_ms: budget("ram_sample_age_ms"),
        gpu_sample_age_ms: budget("gpu_sample_age_ms"),
        ram_available: budget("ram_available_bytes"),
        ram_reserve: budget("fusion_ram_reserve_bytes"),
        vram_free: budget("vram_free_bytes"),
        vram_reserve: budget("fusion_vram_reserve_bytes"),
        worker_limit: budget("fusion_worker_limit_bytes"),
        memory_pressure: MemoryPressure::Unknown,
        temperature_c: d.metrics["temperature_c"].as_f64(),
        temperature_limit_c: d.metrics["fusion_temp_limit"].as_f64(),
        disk_available: budget("disk_free_bytes"),
        traffic_remaining: budget("traffic_remaining"),
        cpu_budget_pct: eligible.then_some(1),
        gpu_duty_pct: budget("fusion_duty_pct").and_then(|v| v.try_into().ok()),
        governor_allowed: eligible,
        busy: false,
    }
}

impl Coordinator {
    pub async fn desktop_smoke_admission(
        &self,
        workers: Vec<DeviceId>,
        parent_bytes: u64,
        shard_bytes: u64,
    ) -> Result<Vec<Value>> {
        let at = self.now();
        self.read(move |db| {
            let bytes = parent_bytes.saturating_add(shard_bytes).saturating_add(768 * 4 + 65_536);
            let requirement = Requirement {
                workload: Workload::Training,
                backend: kvalah_protocol::dto::Backend::Mock,
                runtime: None,
                model: None,
                context: 256,
                ram_bytes: parent_bytes,
                vram_bytes: 0,
                disk_bytes: bytes,
                traffic_bytes: bytes,
                calibration: None,
            };
            workers.into_iter().map(|id| {
                let d = Device::get(db, &id, true)?;
                let signed: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM kvalah_coordinator_heartbeat_v1 WHERE device_id=? AND session_id=?)",
                    params![id.as_str(), d.session], |r| r.get(0),
                ).map_err(sql_error)?;
                let online = d.heartbeat.is_some_and(|time| at.saturating_sub(time) <= 30_000);
                let reason = if d.state != Registration::Active {
                    json!(if d.state == Registration::Pending { "pending_approval" } else { "revoked" })
                } else if !online || !signed {
                    json!(if online { "waiting_heartbeat" } else { "device_offline" })
                } else if backend(&d.caps) != Some(kvalah_protocol::dto::Backend::Mock) ||
                    !d.caps["variants"].as_array().is_some_and(|variants| variants.iter().any(|variant|
                        variant["profile_id"] == kvalah_protocol::legacy::TEST_PROFILE &&
                        variant["variant_id"] == "mock" && variant["files_digest"].is_null())) {
                    json!("model_mismatch")
                } else {
                    json!(admit(&requirement, &snapshot(&d), at).err())
                };
                Ok(json!({"id":id,"online":online,"authorization":d.state,"reason":reason,
                    "variant":"mock","digest":null,"verified":false,"backend":d.caps["backend"],
                    "runtime":d.caps["runtime_check"],"required_bytes":bytes}))
            }).collect()
        }).await
    }

    pub(crate) async fn claim(&self, device: DeviceId, body: Value) -> Result<Value> {
        let clock = self.clock.clone();
        let required_schema = schema_digest()?;
        let project = self.identity.project.clone();
        let result=self.store.transaction_with_context(Store::Coordinator,Store::Fusion,move |tx,fusion| {
            let at=clock();
            let d=Device::get(tx,&device,false)?;
            let sid=d.check_session(session(&body))?;
            let bytes=body.get("available_payload_bytes").map(|v|v.as_u64().filter(|n|*n<=kvalah_core::MAX_SAFE_INTEGER)
                .ok_or_else(||err(ErrorCode::InvalidSchema,"invalid traffic budget"))).transpose()?;
            if d.status["drain"]==true { return Ok((no_task("drained",30),false)); }
            if crate::evaluation::active(fusion, &device, at)? {return Ok((no_task("evaluation_in_progress",5),false));}
            if crate::training::active(fusion, &device, at)? {return Ok((no_task("fusion_training_in_progress",5),false));}
            if d.caps["preflight_ok"]!=true { return Ok((no_task("preflight_required",30),false)); }
            let mut active=tx.prepare("SELECT e.id,e.current_round,r.attempt,r.deadline_at,e.config_hash,e.frozen_a_hash FROM experiments e
                JOIN rounds r ON r.experiment_id=e.id AND r.idx=e.current_round
                JOIN kvalah_coordinator_plan_v1 p ON (p.experiment_id,p.idx,p.attempt)=(r.experiment_id,r.idx,r.attempt)
                WHERE e.state='RUNNING' AND r.state IN ('OPEN','COLLECTING') ORDER BY e.created_at,e.id").map_err(sql_error)?;
            let rounds=active.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,u64>(1)?,r.get::<_,u64>(2)?,
                r.get::<_,u64>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?)))
                .map_err(sql_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(sql_error)?;
            if rounds.is_empty() { return Ok((no_task("no_running_experiment",15),false)); }
            let signed:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM kvalah_coordinator_heartbeat_v1 WHERE device_id=? AND session_id=?)",
                params![device.as_str(),sid],|r|r.get(0)).map_err(sql_error)?;
            if !signed { return Ok((no_task("stale_telemetry",5),false)); }
            let mut device_view=snapshot(&d);
            for (id,idx,generation,deadline,cfg_hash,frozen) in rounds {
                let plan=get_plan(tx,&id,idx,generation)?;
                let requested=plan.config["target_device_ids"].as_array();
                if !compatible(&plan,&d)||requested.is_some_and(|v|!v.iter().any(|x|x==device.as_str())) {continue;}
                let confirmed=plan.contract.clone().confirm(plan.confirmed_digest)?;
                let contract=confirmed.contract();
                if contract.slots[0].worker.is_some() && !contract.slots.iter().any(|s|s.worker.as_ref()==Some(&device)) { continue; }
                device_view.model=plan.model_digest;
                let parent=artifact(tx,contract.parent)?;
                let mut requirement=Requirement{workload:Workload::Training,backend:plan.variant.backend(),
                    runtime:None,model:plan.model_digest,context:contract.context,ram_bytes:parent.bytes,
                    vram_bytes:0,disk_bytes:0,traffic_bytes:0,calibration:None};
                if admit(&requirement,&device_view,at).is_err() { continue; }
                let mine=tx.query_row("SELECT t.task_id,t.state,t.lease_expires_at,t.manifest FROM tasks t
                    JOIN assignments a ON a.id=t.assignment_id WHERE t.device_id=? AND (a.experiment_id,a.round_idx,a.round_attempt)=(?,?,?)
                    AND t.state IN ('leased','accepted') ORDER BY t.attempt DESC LIMIT 1",params![device.as_str(),id,idx,generation],
                    |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,u64>(2)?,r.get::<_,String>(3)?))).optional().map_err(sql_error)?;
                if let Some((task_id,state,end,manifest))=mine {
                    if state=="accepted" {return Ok((no_task("waiting_round",5),false));}
                    if end<=at {
                        expire(tx,at)?;
                        return Ok((no_task("lease_expiring",2),false));
                    }
                    let mut manifest:Value=decode(&manifest)?;
                    Task::get(tx,&task_id,&device)?.bind(tx,&task_id,sid,None)?;
                    manifest["lease_expires_at"]=json!(end);
                    return Ok((json!({"task":manifest,"resumed":true}),true));
                }
                expire(tx,at)?;
                let busy:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM tasks WHERE device_id=? AND state='leased') OR
                    EXISTS(SELECT 1 FROM round_reuse x JOIN assignments a ON x.assignment_id=a.id JOIN updates u USING(update_id)
                    WHERE (a.experiment_id,a.round_idx,a.round_attempt)=(?,?,?) AND u.device_id=?)",
                    params![device.as_str(),id,idx,generation,device.as_str()],|r|r.get(0)).map_err(sql_error)?;
                if busy {return Ok((no_task("waiting_round",5),false));}
                let ttl=plan.config["lease_ttl_s"].as_u64().ok_or_else(||err(ErrorCode::HashMismatch,"missing lease TTL"))?;
                if deadline.saturating_sub(at)<ttl*500 {return Ok((no_task("round_closing",5),false));}
                let mut assignments=tx.prepare("SELECT id,slot FROM assignments WHERE (experiment_id,round_idx,round_attempt)=(?,?,?)
                    AND state='open' ORDER BY slot").map_err(sql_error)?;
                let open=assignments.query_map(params![id,idx,generation],|r|Ok((r.get::<_,String>(0)?,r.get::<_,u16>(1)?)))
                    .map_err(sql_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(sql_error)?;
                let preferred=if plan.config["adaptive_scheduler"]==true {
                    let average:f64=tx.query_row("SELECT coalesce(avg(CAST(json_extract(metrics,'$.tokens_per_s') AS REAL)),0)
                        FROM devices WHERE id<>? AND last_heartbeat>? AND state='active' AND json_extract(status,'$.eligible')=1",
                        params![device.as_str(),at.saturating_sub(30_000)],|r|r.get(0)).map_err(sql_error)?;
                    let speed=d.metrics["tokens_per_s"].as_f64().unwrap_or(0.0).max(0.0);
                    let rejected=d.metrics["tasks_rejected"].as_f64().unwrap_or(0.0).max(0.0);
                    let accepted=d.metrics["tasks_accepted"].as_f64().unwrap_or(0.0).max(1.0);
                    Some(speed>0.0 && speed/(1.0+rejected/accepted)>average)
                } else { None };
                let chosen=confirmed.select_slot(open.iter().map(|(_,n)|*n),&device,preferred)
                    .and_then(|slot|open.into_iter().find(|(_,index)|*index==slot));
                let Some((assignment,slot))=chosen else {return Ok((no_task("all_assignments_leased",5),false));};
                let slot=&contract.slots[usize::from(slot)];
                let shard=artifact(tx,slot.shard)?;
                let required=parent.bytes.saturating_add(shard.bytes).saturating_add(768*4+65536);
                if bytes.is_some_and(|n|n<required)||device_view.traffic_remaining.is_none_or(|n|n<required) {
                    let mut reason=no_task("insufficient_traffic_budget",20);
                    reason["required_bytes"]=json!(required);
                    return Ok((reason,false));
                }
                requirement.traffic_bytes=required;
                requirement.disk_bytes=required;
                if admit(&requirement,&device_view,at).is_err() {continue;}
                if plan.config["adaptive_scheduler"]==true && d.network_quality(at).cannot_finish(
                    kvalah_scheduler::NetworkUse::DistributedTraining,
                    required, deadline.saturating_sub(at),
                ) {
                    return Ok((no_task("network_transfer_budget",20),false));
                }
                let attempt:u64=tx.query_row("SELECT coalesce(max(attempt),0)+1 FROM tasks WHERE assignment_id=?",[&assignment],|r|r.get(0)).map_err(sql_error)?;
                let task_id=hex_id::<16>("task-")?;
                let lease_id=hex_id::<12>("lease-")?;
                let expires=at.saturating_add(ttl*1000).min(deadline);
                let optimizer=plan.config["optimizer"].clone();
                let optimizer_hash=sha256(&canonical(&optimizer)?);
                let mut manifest=json!({
                    "protocol_version":"2.0","task_type":"ffa_lora_sft","task_id":task_id,"lease_id":lease_id,
                    "attempt":attempt,"project_id":project,"experiment_id":id,"run_id":plan.run_id,"round":idx,
                    "round_attempt":generation,"device_id":device,"model_profile":plan.variant.profile(),
                    "model_variant_id":plan.variant.variant(),"model_files_digest":plan.model_digest,
                    "base_adapter_hash":contract.parent,"frozen_A_hash":frozen,"schema_hash":required_schema,
                    "dataset_shard_hash":slot.shard,"row_ids":slot.row_ids,"base_adapter_bytes":parent.bytes,
                    "dataset_shard_bytes":shard.bytes,"expected_supervised_tokens":slot.tokens,
                    "mask_checksum":slot.mask_checksum,"config_hash":cfg_hash,"optimizer_hash":optimizer_hash,
                    "local_steps":slot.steps,"batch_size":plan.config["batch_size"],"grad_accum":plan.config["grad_accum"],
                    "max_length":contract.context,"optimizer":optimizer,"rank":4,"alpha":8,
                    "update_kind":"absolute_b","lease_ttl_seconds":ttl,"lease_expires_at":expires,
                    "round_deadline_at":deadline,"issued_at":at
                });
                // The Node task envelope already binds the lease, device and immutable artifacts.
                let stored=String::from_utf8(canonical(&manifest)?).map_err(|_|err(ErrorCode::Internal,"invalid task encoding"))?;
                tx.execute("INSERT INTO tasks(task_id,lease_id,attempt,assignment_id,device_id,state,leased_at,lease_expires_at,manifest)
                    VALUES(?,?,?,?,?,'leased',?,?,?)",params![task_id,lease_id,attempt,assignment,device.as_str(),at,expires,stored]).map_err(sql_error)?;
                tx.execute("INSERT INTO kvalah_coordinator_task_session_v1 VALUES(?,?)",params![task_id,sid]).map_err(sql_error)?;
                tx.execute("UPDATE assignments SET state='leased' WHERE id=? AND state='open'",[&assignment]).map_err(sql_error)?;
                tx.execute("UPDATE rounds SET state='COLLECTING' WHERE (experiment_id,idx,attempt)=(?,?,?) AND state='OPEN'",
                    params![id,idx,generation]).map_err(sql_error)?;
                event(tx,at,("info","task.leased"),(Some(&id),Some(device.as_str()),Some(&task_id)),&json!({"attempt":attempt,"slot_tokens":slot.tokens}))?;
                return Ok((json!({"task":manifest.take()}),true));
            }
            Ok((no_task("no_compatible_task",15),false))
        })?.resolve().await?;
        let (mut reply, signed) = result;
        if signed {
            reply["signature"] = json!(self.identity.sign(&reply["task"])?);
        }
        Ok(reply)
    }

    pub(crate) async fn task_action(
        &self,
        device: DeviceId,
        id: String,
        action: &'static str,
        body: Value,
    ) -> Result<Value> {
        let clock = self.clock.clone();
        self.write(move |tx| {
            let at=clock();
            let d=Device::get(tx,&device,false)?;
            let sid=d.check_session(session(&body))?;
            let task=Task::get(tx,&id,&device)?;
            let lease=body["lease_id"].as_str().ok_or_else(||err(ErrorCode::InvalidSchema,"lease_id required"))?;
            task.bind(tx,&id,sid,Some(lease))?;
            if action=="abandon" {
                if task.state!="leased" { return Ok(json!({"ok":true,"state":task.state})); }
                let reason=text(&body["reason"],80);
                tx.execute("UPDATE tasks SET state='abandoned',reason=? WHERE task_id=?",params![reason,id]).map_err(sql_error)?;
                tx.execute("UPDATE assignments SET state='open' WHERE id=? AND state='leased'",[task.assignment]).map_err(sql_error)?;
                event(tx,at,("info","task.abandoned"),(None,Some(device.as_str()),Some(&id)),&json!({"reason":reason}))?;
                return Ok(json!({"ok":true}));
            }
            task.current(at)?;
            match action {
                "renew" => {
                    let upload=matches!(body["phase"].as_str(),Some("upload"|"finalize"));
                    let ttl=task.manifest["lease_ttl_seconds"].as_u64().ok_or_else(||err(ErrorCode::HashMismatch,"missing lease TTL"))?;
                    let ttl=ttl.saturating_mul(if upload {1500} else {1000});
                    let expiry=at.saturating_add(ttl).max(task.expires).min(task.deadline);
                    tx.execute("UPDATE tasks SET lease_expires_at=?,renewed_at=? WHERE task_id=?",params![expiry,at,id]).map_err(sql_error)?;
                    Ok(json!({"lease_expires_at":expiry,"round_deadline_at":task.deadline,"server_time":at}))
                }
                "progress" => {
                    let direct=|k:&str|body[k].as_i64().filter(|n|n.unsigned_abs()<=kvalah_core::MAX_SAFE_INTEGER);
                    let progress=json!({"step":direct("step"),"steps":direct("steps"),"supervised_tokens":direct("supervised_tokens"),
                        "loss":body["loss"].as_f64(),"state":body["state"].as_str().map(|_|text(&body["state"],24)),
                        "self_reported":true,"at":at});
                    tx.execute("UPDATE tasks SET progress=? WHERE task_id=?",params![record(&progress)?,id]).map_err(sql_error)?;
                    Ok(json!({"ok":true}))
                }
                _=>Err(err(ErrorCode::NotFound,"not found")),
            }
        }).await
    }

    pub(crate) async fn worker_artifact(
        &self,
        id: DeviceId,
        digest: Sha256Digest,
    ) -> Result<Vec<u8>> {
        let cas = self.cas.clone();
        let at = self.now();
        self.read(move |tx| {
            Device::get(tx,&id,false)?;
            let requested=digest.to_string();
            let allowed:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM tasks t JOIN kvalah_coordinator_task_session_v1 s USING(task_id)
                WHERE t.device_id=? AND (t.state IN ('accepted','submitted') OR t.state='leased' AND t.lease_expires_at>?)
                AND (json_extract(t.manifest,'$.base_adapter_hash')=? OR json_extract(t.manifest,'$.dataset_shard_hash')=?))",
                params![id.as_str(),at,requested,requested],|r|r.get(0)).map_err(sql_error)?;
            if !allowed {return Err(err(ErrorCode::ForbiddenScope,"artifact is outside this device scope"));}
            let artifact=artifact(tx,digest)?;
            if artifact.bytes>MAX_UPDATE as u64 {return Err(err(ErrorCode::TooLarge,"artifact exceeds laboratory limit"));}
            let mut data=Vec::new();
            cas.download(artifact,&mut data)?;
            Ok(data)
        }).await
    }
}
