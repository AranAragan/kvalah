//! Controlled Expert Fusion training. Only explicitly confirmed laboratory
//! rounds are eligible for assignment by the Rust Coordinator.
use super::*;
use crate::{
    enrollment::Device,
    evaluation::{control::Control, exists, safe, snapshot, uuid},
};
use kvalah_core::{DeviceId, MAX_SAFE_INTEGER, Sha256Digest};
use kvalah_fusion::{registry::Spec, training as memory, training_evidence};
use kvalah_security::{EnvelopeKind, verify_envelope};
use kvalah_storage::{FusionFeature, StreamLayout};
use serde::Deserialize;
use serde_json::json;

#[cfg(feature = "local-cpu-validation")]
pub mod cpu_validation;
mod desktop;
mod provision;
mod upload;
mod validation;
pub use provision::TrainingRequest;

const TTL: u64 = 120_000;
const DELIVERY_MS: u64 = 24 * 60 * 60 * 1000;
const MIB: u64 = 1 << 20;

struct Round {
    id: String,
    expert: String,
    status: String,
    config: Value,
    spec: Spec,
    expires: u64,
}

fn active_run(tx: &Connection, id: &str) -> Result<Round> {
    let raw=tx.query_row("SELECT r.expert,r.status,r.config,e.spec,c.expires,c.record,c.sha256 FROM runs r
        JOIN kvalah_rust_fusion_runs_v1 native ON native.id=r.id
        JOIN experts e ON e.id=r.expert JOIN fusion_round_contracts_v1 c ON c.id=native.contract WHERE r.id=?",
        [id],|r|Ok((r.get(0)?,r.get(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get(4)?,r.get::<_,String>(5)?,r.get::<_,String>(6)?)))
        .optional().map_err(sql_error)?.ok_or_else(||err(ErrorCode::NotFound,"controlled Fusion round was not confirmed by this Coordinator"))?;
    let config: Value = decode(&raw.2)?;
    let mut saved: Value = decode(&raw.5)?;
    let sha: Sha256Digest = raw.6.parse()?;
    if sha256(&canonical(&saved)?) != sha {
        return Err(err(
            ErrorCode::HashMismatch,
            "confirmed Fusion contract has changed",
        ));
    }
    saved["expires"] = json!(raw.4);
    saved["sha256"] = json!(sha);
    if canonical(&config["contract"])? != canonical(&saved)? {
        return Err(err(
            ErrorCode::HashMismatch,
            "running Fusion round differs from confirmed slot binding",
        ));
    }
    Ok(Round {
        id: id.into(),
        expert: raw.0,
        status: raw.1,
        config,
        spec: decode(&raw.3)?,
        expires: raw.4,
    })
}

fn index_for(round: &Round, device: &DeviceId) -> Option<usize> {
    round.config["contract"]["slots"]
        .as_array()?
        .iter()
        .position(|s| s["device_id"] == device.as_str())
}

struct TrainingLease {
    id: String,
    round: Round,
    slot: usize,
    device: DeviceId,
    expiry: u64,
    state: String,
    manifest: Value,
    progress: Value,
    result: Option<Value>,
    session: String,
}

fn lease(
    tx: &Connection,
    id: &str,
    who: &DeviceId,
    authority: &LabIdentity,
) -> Result<TrainingLease> {
    let raw=tx.query_row("SELECT l.run,l.slot,l.device,l.expiry,l.state,l.manifest,l.progress,l.result,n.session FROM leases l
        JOIN kvalah_rust_fusion_lease_sessions_v1 n ON n.id=l.id WHERE l.id=?",[id],
        |r|Ok((r.get::<_,String>(0)?,r.get::<_,usize>(1)?,r.get::<_,String>(2)?,r.get(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?,
            r.get::<_,Option<String>>(6)?,r.get::<_,Option<String>>(7)?,r.get(8)?)))
        .optional().map_err(sql_error)?.ok_or_else(||err(ErrorCode::NotOwner,"Fusion lease is unavailable for this Worker"))?;
    if raw.2 != who.as_str() {
        return Err(err(
            ErrorCode::NotOwner,
            "Fusion lease is unavailable for this Worker",
        ));
    }
    let round = active_run(tx, &raw.0)?;
    let key = PublicIdentity::from_spki_b64(&authority.public)?;
    let signed = verify_envelope(raw.5.as_bytes(), &key)?;
    let m: Value = serde_json::from_slice(signed.canonical_payload())
        .map_err(|_| err(ErrorCode::InvalidSchema, "invalid training assignment"))?;
    let terminal = raw.7.is_some() && matches!(raw.4.as_str(), "committed" | "cancelled");
    let previous = terminal
        && m["round"]
            .as_u64()
            .zip(round.config["round"].as_u64())
            .is_some_and(|(old, now)| old < now);
    let slot = &round.config["contract"]["slots"][raw.1];
    let train = &round.config["tasks"][raw.1]["train"];
    if signed.kind() != &EnvelopeKind::Manifest
        || m["kind"] != "worker-task"
        || m["id"] != id
        || m["run"] != raw.0
        || m["device"] != who.as_str()
        || !previous
            && (m["parent"] != round.config["parent"]
                || m["expected_tokens"] != slot["tokens"]
                || m["training"]["local_steps"] != slot["steps"]
                || m["round_contract_sha256"] != round.config["contract"]["sha256"]
                || m["round_deadline_at"] != round.expires
                || m["model_sha256"] != slot["model_sha256"]
                || m["backend"] != slot["backend"]
                || m["schema"] != json!(round.spec.schema_sha256)
                || m["runtime_evidence"] != slot["runtime"]
                || m["artifacts"][0] != round.config["weight"]
                || m["artifacts"][1] != *train)
    {
        return Err(err(
            ErrorCode::Stale,
            "saved lease is outside the immutable training contract",
        ));
    }
    Ok(TrainingLease {
        id: id.into(),
        round,
        slot: raw.1,
        device: who.clone(),
        expiry: raw.3,
        state: raw.4,
        manifest: m,
        progress: raw.6.map(|v| decode(&v)).transpose()?.unwrap_or_default(),
        result: raw.7.map(|v| decode(&v)).transpose()?,
        session: raw.8,
    })
}

fn authorized(
    tx: &Connection,
    l: &TrainingLease,
    device: &Device,
    at: u64,
    delivery: bool,
) -> Result<()> {
    let Some(session) = device.session.as_deref() else {
        return Err(err(ErrorCode::SessionRequired, "start a Worker session"));
    };
    if delivery && l.result.is_some() {
        return Ok(());
    }
    if l.round.status != "RUNNING"
        || Control::read(tx, &l.id, at)?.is_some_and(|c| c.state.terminal())
    {
        return Err(err(
            ErrorCode::Stale,
            "controlled training assignment was terminated",
        ));
    }
    if at >= l.round.expires {
        return Err(err(
            ErrorCode::LeaseExpired,
            "controlled round deadline elapsed",
        ));
    }
    if l.state == "leased" && l.expiry > at && (l.session == session || delivery) {
        return Ok(());
    }
    if delivery
        && matches!(l.state.as_str(), "leased" | "expired")
        && at < l.expiry.saturating_add(DELIVERY_MS)
    {
        let superseded = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM leases WHERE run=? AND round=? AND slot=? AND id<>?
            AND state IN ('leased','accepted','committed'))",
                params![l.round.id, l.manifest["round"].as_u64(), l.slot, l.id],
                |r| r.get::<_, bool>(0),
            )
            .map_err(sql_error)?;
        if !superseded {
            return Ok(());
        }
    }
    if l.session != session {
        return Err(err(
            ErrorCode::SessionSuperseded,
            "training lease requires its original session",
        ));
    }
    Err(err(
        ErrorCode::LeaseExpired,
        "Fusion training lease expired",
    ))
}

fn expire(tx: &Connection, at: u64) -> Result<()> {
    tx.execute(
        "UPDATE leases SET state='restart_required' WHERE state='leased' AND id IN (
        SELECT l.id FROM leases l JOIN kvalah_rust_fusion_lease_sessions_v1 n USING(id)
        JOIN fusion_assignment_controls_v1 c USING(id) WHERE c.hold_until<=?)",
        [at],
    )
    .map_err(sql_error)?;
    tx.execute(
        "UPDATE leases SET state='expired' WHERE expiry<=? AND state='leased' AND id IN (
        SELECT id FROM kvalah_rust_fusion_lease_sessions_v1)",
        [at],
    )
    .map_err(sql_error)?;
    tx.execute("UPDATE leases SET state='cancelled',result=CASE WHEN result IS NULL THEN NULL ELSE json_set(result,'$.status','cancelled') END
        WHERE state IN ('leased','accepted','expired') AND run IN (SELECT r.id FROM runs r JOIN kvalah_rust_fusion_runs_v1 f USING(id)
        JOIN fusion_round_contracts_v1 c ON c.id=f.contract WHERE r.status='RUNNING' AND c.expires<=?)",[at]).map_err(sql_error)?;
    tx.execute("UPDATE experts SET status='REJECTED' WHERE status='TRAINING' AND id IN (
        SELECT r.expert FROM runs r JOIN kvalah_rust_fusion_runs_v1 f USING(id)
        JOIN fusion_round_contracts_v1 c ON c.id=f.contract WHERE r.status='RUNNING' AND c.expires<=?)",[at]).map_err(sql_error)?;
    tx.execute("UPDATE runs SET status='REJECTED_QUORUM',failure='CONTROLLED_ROUND_TIMEOUT' WHERE status='RUNNING' AND id IN (
        SELECT r.id FROM kvalah_rust_fusion_runs_v1 r JOIN fusion_round_contracts_v1 c ON c.id=r.contract WHERE c.expires<=?)",[at]).map_err(sql_error)?;
    Ok(())
}

fn value(v: &impl Serialize) -> Result<Value> {
    serde_json::to_value(v).map_err(|_| {
        err(
            ErrorCode::InvalidSchema,
            "cannot encode Fusion training state",
        )
    })
}

fn decision(
    code: &str,
    round: Option<&Round>,
    target: &DeviceId,
    at: u64,
    measurement: Option<&memory::Decision>,
) -> Value {
    json!({"code":code,"expert_id":round.map(|r|&r.expert),"run_id":round.map(|r|&r.id),"round":round.map(|r| &r.config["round"]),
        "device_id":target,"at":at,"required":measurement.map(|d|&d.required),"available":measurement.map(|d|&d.available),"remediation":null})
}

fn save_decision(tx: &Connection, v: &Value) -> Result<()> {
    if let (Some(run), Some(round), Some(device), Some(code), Some(at)) = (
        v["run_id"].as_str(),
        v["round"].as_u64(),
        v["device_id"].as_str(),
        v["code"].as_str(),
        v["at"].as_u64(),
    ) {
        tx.execute("INSERT INTO fusion_decisions VALUES (?,?,?,?,?,?) ON CONFLICT(run,round,device) DO UPDATE SET code=excluded.code,at=excluded.at,detail=excluded.detail",
            params![run,round,device,code,at,record(v)?]).map_err(sql_error)?;
        tx.execute("DELETE FROM fusion_decisions WHERE rowid IN (SELECT rowid FROM fusion_decisions ORDER BY at DESC,rowid DESC LIMIT -1 OFFSET 512)",[]).map_err(sql_error)?;
    }
    Ok(())
}

pub(crate) fn active(tx: &Connection, id: &DeviceId, at: u64) -> Result<bool> {
    if !exists(tx, "leases")? {
        return Ok(false);
    }
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM leases WHERE device=? AND state='leased' AND expiry>?)",
        params![id.as_str(), at],
        |r| r.get(0),
    )
    .map_err(sql_error)
}

fn other_load(fusion: &Connection, coord: &Connection, id: &DeviceId, at: u64) -> Result<bool> {
    if crate::evaluation::active(fusion, id, at)? {
        return Ok(true);
    }
    coord.query_row("SELECT EXISTS(SELECT 1 FROM tasks WHERE device_id=? AND state='leased' AND lease_expires_at>?)",
        params![id.as_str(),at],|r|r.get(0)).map_err(sql_error)
}

fn calibrated(
    tx: &Connection,
    d: &Device,
    id: &DeviceId,
    profile: &Value,
    at: u64,
) -> Result<Option<(memory::Calibration, Timestamp)>> {
    let key = sha256(&canonical(profile)?);
    let raw=tx.query_row("SELECT e.envelope,c.trusted_at FROM fusion_memory_calibrations_v1 c
        JOIN fusion_training_calibration_signatures_v1 e USING(id) WHERE c.profile_key=? AND c.device=?
        AND c.trusted_at IS NOT NULL AND c.expires>? ORDER BY c.trusted_at DESC,c.rowid DESC LIMIT 1",
        params![key.to_string(),id.as_str(),at],|r|Ok((r.get::<_,String>(0)?,r.get::<_,u64>(1)?))).optional().map_err(sql_error)?;
    raw.map(|(wire, trusted)| {
        let proof = memory::verify_mlx(
            &decode(&wire)?,
            &PublicIdentity::from_spki_b64(&d.key)?,
            id.as_str(),
            at.try_into()?,
        )?;
        if proof.profile_key() != key {
            return Err(err(
                ErrorCode::HashMismatch,
                "training calibration identity changed",
            ));
        }
        Ok((proof, trusted.try_into()?))
    })
    .transpose()
}

struct Check<'a> {
    point: (&'a DeviceId, &'a Device, u64),
    worker_budget: Option<u64>,
    busy: bool,
}

fn admit(
    tx: &Connection,
    coord: &Connection,
    r: &Round,
    slot: usize,
    d: Check<'_>,
) -> Result<memory::Decision> {
    let spec = &r.spec;
    let bound = &r.config["contract"]["slots"][slot];
    let task = &r.config["tasks"][slot];
    let (id, device, at) = d.point;
    let survey = snapshot(coord, id, device, at)?;
    let mask: Option<Vec<String>> = safe(&task["parameter_mask"])?;
    let req = memory::Request {
        expert: spec,
        backend: safe(&bound["backend"])?,
        model: safe(&bound["model_sha256"])?,
        context: safe(&r.config["maxLength"])?,
        steps: safe(&task["steps"])?,
        layout: safe(&r.config["modelLayout"])?,
        mask: mask.as_deref(),
        train_bytes: safe(&task["train"]["bytes"])?,
        weight_bytes: safe(&r.config["weight"]["bytes"])?,
        result_bytes: task["result_bytes"].as_u64().unwrap_or(spec.bytes),
    };
    let calibration = if req.backend == memory::Backend::Mlx {
        memory::mlx_profile(&req, &survey)
            .ok()
            .map(|p| calibrated(tx, device, id, &p, at))
            .transpose()?
            .flatten()
    } else {
        None
    };
    let mut out = memory::assess(
        &req,
        &survey,
        calibration.as_ref().map(|(c, t)| (c, *t)),
        at.try_into()?,
        d.busy,
        d.worker_budget,
    )?;
    if out.code.is_none() && bound["runtime"] != device.caps["runtime_check"]["evidence"] {
        out.code = Some("RUNTIME_MISMATCH");
    }
    Ok(out)
}

impl Coordinator {
    pub async fn enable_fusion_training(&self) -> Result<()> {
        self.store
            .activate_fusion(FusionFeature::Training)?
            .resolve()
            .await?;
        self.store.transaction(Store::Fusion,|db|{
            db.execute_batch("CREATE TABLE IF NOT EXISTS kvalah_rust_fusion_runs_v1(id TEXT PRIMARY KEY REFERENCES runs(id),contract TEXT NOT NULL REFERENCES fusion_round_contracts_v1(id));
                CREATE TABLE IF NOT EXISTS kvalah_rust_fusion_lease_sessions_v1(id TEXT PRIMARY KEY REFERENCES leases(id),session TEXT NOT NULL);
                CREATE TABLE IF NOT EXISTS kvalah_rust_fusion_uploads_v1(id TEXT PRIMARY KEY REFERENCES leases(id),layout TEXT NOT NULL,bytes INTEGER NOT NULL,expires INTEGER NOT NULL);
                CREATE TABLE IF NOT EXISTS kvalah_rust_fusion_upload_parts_v1(id TEXT NOT NULL REFERENCES kvalah_rust_fusion_uploads_v1(id) ON DELETE CASCADE,
                idx INTEGER NOT NULL,hash TEXT NOT NULL,PRIMARY KEY(id,idx));
                CREATE TABLE IF NOT EXISTS kvalah_rust_fusion_staged_bytes_v1(id TEXT NOT NULL,idx INTEGER NOT NULL,
                payload BLOB NOT NULL CHECK(length(payload) BETWEEN 1 AND 4194304),PRIMARY KEY(id,idx),
                FOREIGN KEY(id,idx) REFERENCES kvalah_rust_fusion_upload_parts_v1(id,idx) ON DELETE CASCADE);
                CREATE TABLE IF NOT EXISTS kvalah_rust_fusion_receipt_bytes_v1(assignment TEXT PRIMARY KEY REFERENCES fusion_training_receipts_v1(assignment),
                wire_sha256 TEXT NOT NULL,envelope BLOB NOT NULL);").map_err(sql_error)
        })?.resolve().await?;
        self.training_enabled.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn training_ready(&self) -> Result<()> {
        if self.training_enabled.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(err(
                ErrorCode::NotFound,
                "managed Fusion training is not configured",
            ))
        }
    }

    async fn training_write<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Connection, &Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.training_ready()?;
        self.store
            .transaction_with_context(Store::Fusion, Store::Coordinator, move |fusion, coord| {
                op(fusion, coord)
            })?
            .resolve()
            .await
    }

    pub(crate) async fn tick_fusion_training(&self) -> Result<()> {
        if !self.training_enabled.load(Ordering::Acquire) {
            return Ok(());
        }
        let clock = self.clock.clone();
        self.training_write(move |tx, _| {
            let at = clock();
            expire(tx, at)?;
            tx.execute(
                "DELETE FROM kvalah_rust_fusion_uploads_v1 WHERE expires<=?",
                [at],
            )
            .map_err(sql_error)?;
            Ok(())
        })
        .await?;
        self.resume_training_aggregation().await?;
        self.resume_training_planning().await
    }

    pub(crate) async fn fusion_training_claim(
        &self,
        device: DeviceId,
        body: Value,
    ) -> Result<Value> {
        let authority = self.identity.clone();
        let clock = self.clock.clone();
        self.training_write(move|tx,coord|{
            let at=clock();
            let d=Device::get(coord,&device,false)?;
            let session=d.session.as_deref().ok_or_else(||err(ErrorCode::SessionRequired,"start a Worker session"))?;
            if body["consent"]!=true{return Ok(json!({"task":null,"decision":decision("FUSION_DISABLED",None,&device,at,None)}));}
            let available=body["available_bytes"].as_u64().filter(|n|*n<=MAX_SAFE_INTEGER)
                .ok_or_else(||err(ErrorCode::InvalidSchema,"invalid Worker traffic budget"))?;
            let instance=body["worker_instance"].as_str().filter(|id|super::api::uuid(id))
                .ok_or_else(||err(ErrorCode::RuntimeMismatch,"verified Worker process identity required"))?;
            expire(tx,at)?;
            let prior=tx.query_row("SELECT id FROM leases WHERE device=? AND state='leased'",[device.as_str()],|r|r.get::<_,String>(0))
                .optional().map_err(sql_error)?;
            if let Some(id)=prior{
                let l=lease(tx,&id,&device,&authority)?;
                if l.manifest["worker_instance"]!=instance||l.session!=session{
                    if let Some(mut c)=Control::read(tx,&id,at)?{c.restart(tx,"WORKER_PROCESS_CHANGED",at)?;}
                    tx.execute("UPDATE leases SET state='restart_required' WHERE id=?",[id]).map_err(sql_error)?;
                    return Ok(json!({"task":null,"decision":decision("RESTART_REQUIRED",Some(&l.round),&device,at,None)}));
                }
                let check=admit(tx,coord,&l.round,l.slot,Check{point:(&device,&d,at),worker_budget:Some(available),busy:other_load(tx,coord,&device,at)?})?;
                if let Some(code)=check.code{return Ok(json!({"task":null,"decision":decision(code,Some(&l.round),&device,at,Some(&check))}));}
                let signature=authority.sign(&l.manifest)?;
                return Ok(json!({"task":{"manifest":l.manifest,"signature":signature},"public_key":authority.public}));
            }
            let mut stmt=tx.prepare("SELECT r.id FROM runs r JOIN kvalah_rust_fusion_runs_v1 n USING(id) WHERE r.status='RUNNING'
                ORDER BY r.created,r.rowid LIMIT 128").map_err(sql_error)?;
            let rows=stmt.query_map([],|r|r.get::<_,String>(0)).map_err(sql_error)?;
            let mut waiting=decision("NO_COMPATIBLE_TASK",None,&device,at,None);
            for row in rows{
                let round=active_run(tx,&row.map_err(sql_error)?)?;
                let Some(slot)=index_for(&round,&device) else{continue;};
                let bound=&round.config["contract"]["slots"][slot];
                let task=&round.config["tasks"][slot];
                let round_no=round.config["round"].as_u64().ok_or_else(||err(ErrorCode::InvalidSchema,"invalid round generation"))?;
                if body["backend"]!=bound["backend"]||body["model_sha256"]!=bound["model_sha256"]{
                    waiting=decision("MODEL_DIGEST_MISMATCH",Some(&round),&device,at,None);
                    continue;
                }
                let taken=tx.query_row("SELECT EXISTS(SELECT 1 FROM leases WHERE run=? AND round=? AND slot=?)",
                    params![round.id,round_no,slot],|r|r.get::<_,bool>(0)).map_err(sql_error)?;
                if taken{
                    waiting=decision("WAITING_FOR_AGGREGATION",Some(&round),&device,at,None);
                    continue;
                }
                let assess=admit(tx,coord,&round,slot,Check{point:(&device,&d,at),worker_budget:Some(available),busy:other_load(tx,coord,&device,at)?})?;
                if let Some(code)=assess.code{
                    waiting=decision(code,Some(&round),&device,at,Some(&assess));
                    save_decision(tx,&waiting)?;
                    continue;
                }
                let transfer = [&round.config["weight"]["bytes"], &task["train"]["bytes"], &task["result_bytes"]]
                    .iter().filter_map(|v| v.as_u64()).fold(0_u64, u64::saturating_add);
                if d.network_quality(at).cannot_finish(
                    kvalah_scheduler::NetworkUse::DistributedTraining, transfer, round.expires.saturating_sub(at),
                ) {
                    waiting=decision("NETWORK_TRANSFER_BUDGET",Some(&round),&device,at,Some(&assess));
                    save_decision(tx,&waiting)?;
                    continue;
                }
                let no_claims=tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM leases WHERE run=? AND round=?)",
                    params![round.id,round_no],|r|r.get::<_,bool>(0)).map_err(sql_error)?;
                if no_claims && !provision::all_ready(tx,coord,&round,&device,at)?{
                    waiting=decision("WAITING_FOR_NAMED_WORKER",Some(&round),&device,at,None);
                    continue;
                }
                let id=uuid()?;
                let expires=(at+TTL).min(round.expires);
                let mut training=value(&round.spec.training)?;
                training["local_steps"]=task["steps"].clone();
                let inner=round.spec.tensors.iter().find(|t|t.name.ends_with(".gate.weight"));
                let mut f=json!({"format":"kvalah-expert-fusion/v1","kind":"worker-task","id":id,"run":round.id,"round":round_no,
                    "expert":round.expert,"device":device,"expires":expires,"parent":round.config["parent"],
                    "schema":round.spec.schema_sha256,"backend":bound["backend"],"model_sha256":bound["model_sha256"],
                    "training":training,"max_length":round.config["maxLength"],"expected_tokens":task["tokens"],
                    "spec":{"key":round.spec.key,"kind":round.spec.kind,"layers":round.spec.layers,"rank":round.spec.rank,"alpha":round.spec.alpha,
                        "intermediate":inner.and_then(|p|p.shape.first()),"training_mode":if inner.is_some_and(|t|!t.trainable){"down"}else{"full"}},
                    "requirements":assess.footprint,"parameter_mask":task["parameter_mask"],"result_bytes":task["result_bytes"],
                    "memory_profile":assess.profile,"runtime_evidence":bound["runtime"],"worker_instance":instance,
                    "round_id":round.config["contract"]["id"],"round_contract_sha256":round.config["contract"]["sha256"],
                    "round_deadline_at":round.expires,"artifacts":[round.config["weight"],task["train"]]});
                if let Some(binding)=body.get("native_training"){
                    if !matches!(bound["backend"].as_str(),Some("cuda"|"mlx")) ||
                        binding["backend"]!=bound["backend"] || binding["tokenizer_contract_sha256"]!=round.config["tokenizer_contract_sha256"]
                        || binding["runtime"]!=bound["runtime"]["fingerprint"] ||
                        binding["model"]!=bound["model_sha256"] || binding["version"]!="native-training/1" ||
                        serde_json::from_value::<Sha256Digest>(binding["preflight_sha256"].clone()).is_err() ||
                        serde_json::from_value::<Sha256Digest>(binding["tokenizer_contract_sha256"].clone()).is_err(){
                        return Err(err(ErrorCode::RuntimeMismatch,"native training profile not bound to this slot"));
                    }
                    f["native_training"]=binding.clone();
                }
                if let Some(encoding)=round.config.get("tokenizer_contract_sha256"){
                    f["tokenizer_contract_sha256"]=encoding.clone();
                }
                if f["parameter_mask"].is_null(){
                    f.as_object_mut().expect("training manifest").remove("parameter_mask");
                }
                let envelope=json!({"signature":authority.sign(&f)?,"manifest":f});
                tx.execute("INSERT INTO leases(id,run,slot,device,expiry,state,manifest,round) VALUES (?,?,?,?,?,'leased',?,?)",
                    params![id,round.id,slot,device.as_str(),expires,record(&envelope)?,round_no]).map_err(sql_error)?;
                tx.execute("INSERT INTO kvalah_rust_fusion_lease_sessions_v1 VALUES (?,?)",params![id,session]).map_err(sql_error)?;
                Control::create(tx,&id,&device,"training",at)?;
                save_decision(tx,&decision("ASSIGNED",Some(&round),&device,at,Some(&assess)))?;
                return Ok(json!({"task":envelope,"public_key":authority.public}));
            }
            Ok(json!({"task":null,"decision":waiting}))
        }).await
    }

    pub(crate) async fn fusion_training_status(
        &self,
        device: DeviceId,
        id: String,
    ) -> Result<Value> {
        let authority = self.identity.clone();
        self.training_write(move|tx,coord|{
            Device::get(coord,&device,false)?;
            let l=lease(tx,&id,&device,&authority)?;
            Ok(l.result.unwrap_or_else(||json!({"id":id,"status":if matches!(l.state.as_str(),"cancelled"|"restart_required"){"cancelled"}else{"pending"}})))
        }).await
    }

    pub(crate) async fn fusion_training_renew(
        &self,
        device: DeviceId,
        id: String,
        body: Value,
    ) -> Result<Value> {
        let authority = self.identity.clone();
        let clock = self.clock.clone();
        self.training_write(move |tx, coord| {
            let at = clock();
            let d = Device::get(coord, &device, false)?;
            let l = lease(tx, &id, &device, &authority)?;
            let control = Control::read(tx, &id, at)?;
            if l.session == d.session.as_deref().unwrap_or_default()
                && control.as_ref().is_some_and(|c| c.state.terminal())
            {
                return Ok(json!({"expires":l.expiry,"control":control}));
            }
            authorized(tx, &l, &d, at, body["delivery"] == true)?;
            let acks = body
                .get("step_events")
                .map(|v| training_evidence::receive_steps(tx, &l.manifest, v))
                .transpose()?;
            let mut reply = json!({"expires":l.expiry,"control":control});
            if let Some(a) = acks {
                reply["step_ack"] = json!(a);
            }
            if l.state != "leased" || l.expiry <= at || l.result.is_some() {
                return Ok(reply);
            }
            let progress = merge_progress(&l, &body)?;
            let expires = (at + TTL).min(l.round.expires);
            tx.execute(
                "UPDATE leases SET expiry=?,progress=? WHERE id=? AND state='leased'",
                params![expires, record(&progress)?, id],
            )
            .map_err(sql_error)?;
            reply["expires"] = json!(expires);
            if let Some(c) = control {
                reply["control"] = c.boundary(tx, &body["boundary"], at, || {
                    Ok(admit(
                        tx,
                        coord,
                        &l.round,
                        l.slot,
                        Check {
                            point: (&device, &d, at),
                            worker_budget: None,
                            busy: other_load(tx, coord, &device, at)?,
                        },
                    )?
                    .code)
                })?;
            }
            if body["signing_lease"] == true
                && reply["control"]["state"] == "RUNNING"
                && body["step"] == l.manifest["training"]["local_steps"]
            {
                let mut current = l.manifest.clone();
                current["expires"] = json!(expires);
                reply["signing_lease"] =
                    json!({"signature":authority.sign(&current)?,"manifest":current});
            }
            Ok(reply)
        })
        .await
    }

    pub(crate) async fn fusion_training_release(
        &self,
        device: DeviceId,
        id: String,
        body: Value,
    ) -> Result<Value> {
        let authority = self.identity.clone();
        let clock = self.clock.clone();
        self.training_write(move |tx, coord| {
            let at = clock();
            let d = Device::get(coord, &device, false)?;
            let l = lease(tx, &id, &device, &authority)?;
            let reason = body["reason"]
                .as_str()
                .filter(|s| {
                    matches!(
                        *s,
                        "TELEMETRY_STALE"
                            | "INSUFFICIENT_VRAM"
                            | "INSUFFICIENT_RAM"
                            | "RESOURCE_POLICY_BLOCKED"
                            | "RESTART_REQUIRED"
                            | "RUNTIME_MISMATCH"
                    )
                })
                .ok_or_else(|| err(ErrorCode::InvalidSchema, "invalid Fusion release reason"))?;
            if l.result.is_some() || l.state != "leased" {
                return Ok(json!({"released":false}));
            }
            authorized(tx, &l, &d, at, false)?;
            if let Some(mut c) = Control::read(tx, &id, at)? {
                c.restart(tx, reason, at)?;
            }
            tx.execute(
                "UPDATE leases SET state='restart_required',expiry=min(expiry,?) WHERE id=?",
                params![at, id],
            )
            .map_err(sql_error)?;
            save_decision(tx, &decision(reason, Some(&l.round), &device, at, None))?;
            Ok(json!({"released":true}))
        })
        .await
    }

    pub(crate) async fn fusion_training_part(
        &self,
        device: DeviceId,
        id: String,
        part: Sha256Digest,
    ) -> Result<Vec<u8>> {
        let authority = self.identity.clone();
        let clock = self.clock.clone();
        let (weights,layout,index)=self.training_write(move|tx,coord|{
            let d=Device::get(coord,&device,false)?;
            let l=lease(tx,&id,&device,&authority)?;
            authorized(tx,&l,&d,clock(),false)?;
            for a in l.manifest["artifacts"].as_array().into_iter().flatten(){
                let layout:StreamLayout=safe(&json!({"sha256":a["sha256"],"bytes":a["bytes"],"chunk_bytes":a["chunk_bytes"],"parts":a["parts"]}))?;
                if let Some(index)=layout.parts.iter().position(|p|p.sha256==part){return Ok((a["stream"]==true,layout,index));}
            }
            Err(err(ErrorCode::ForbiddenScope,"part is outside the training assignment"))
        }).await?;
        let source = if weights {
            self.store.fusion_weights()?
        } else {
            self.store.fusion_cas()?
        }
        .resolve()
        .await?;
        tokio::task::spawn_blocking(move || source.read_part(&layout, index))
            .await
            .map_err(|_| err(ErrorCode::Unavailable, "training artifact reader stopped"))?
    }

    pub(crate) async fn fusion_training_calibration(
        &self,
        device: DeviceId,
        body: Value,
    ) -> Result<Value> {
        let clock = self.clock.clone();
        self.training_write(move|tx,coord|{
            let at=clock();
            let d=Device::get(coord,&device,false)?;
            d.check_session(body["session_id"].as_str())?;
            let proof=calibration_for(&body["envelope"],&d,&device,at)?;
            if canonical(&body["record"])?!=canonical(&body["envelope"]["record"])?{
                return Err(err(ErrorCode::BadSignature,"training calibration body differs from its signature"));
            }
            let id=proof.id().to_string();
            let existing=tx.query_row("SELECT trusted_at FROM fusion_memory_calibrations_v1 WHERE id=?",[&id],
                |r|r.get::<_,Option<u64>>(0)).optional().map_err(sql_error)?;
            if existing.is_none(){
                let count=tx.query_row("SELECT count(*) FROM fusion_memory_calibrations_v1 WHERE device=? AND expires>?",
                    params![device.as_str(),at],|r|r.get::<_,u64>(0)).map_err(sql_error)?;
                if count>=32{return Err(err(ErrorCode::RateLimited,"too many current memory calibrations for this Worker"));}
                tx.execute("INSERT INTO fusion_memory_calibrations_v1 VALUES (?,?,?,?,?,NULL)",
                    params![id,proof.profile_key().to_string(),device.as_str(),proof.record()["expires_at"].as_u64(),record(proof.record())?]).map_err(sql_error)?;
            }
            tx.execute("INSERT OR IGNORE INTO fusion_training_calibration_signatures_v1 VALUES (?,?,?)",
                params![id,record(&body["envelope"])?,d.key]).map_err(sql_error)?;
            Ok(json!({"id":id,"trusted":existing.flatten().is_some()}))
        }).await
    }

    pub async fn trust_training_calibration(
        &self,
        id: Sha256Digest,
        trusted: bool,
    ) -> Result<Value> {
        let clock = self.clock.clone();
        self.training_write(move |tx, coord| {
            let t = clock();
            let raw = tx
                .query_row(
                    "SELECT c.device,c.trusted_at,e.envelope FROM fusion_memory_calibrations_v1 c
                JOIN fusion_training_calibration_signatures_v1 e USING(id) WHERE c.id=?",
                    [id.to_string()],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<u64>>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .map_err(sql_error)?;
            if trusted {
                let d: DeviceId = raw.0.parse()?;
                let peer = Device::get(coord, &d, false)?;
                if calibration_for(&decode(&raw.2)?, &peer, &d, t)?.id() != id {
                    return Err(err(
                        ErrorCode::HashMismatch,
                        "training calibration identity differs",
                    ));
                }
            }
            let at = trusted.then(|| raw.1.unwrap_or(t));
            tx.execute(
                "UPDATE fusion_memory_calibrations_v1 SET trusted_at=? WHERE id=?",
                params![at, id.to_string()],
            )
            .map_err(sql_error)?;
            Ok(json!({"id":id,"trusted_at":at}))
        })
        .await
    }
}

fn calibration_for(
    envelope: &Value,
    d: &Device,
    device: &DeviceId,
    at: u64,
) -> Result<memory::Calibration> {
    let key = PublicIdentity::from_spki_b64(&d.key)?;
    let proof = memory::verify_mlx(envelope, &key, device.as_str(), at.try_into()?)?;
    let profile = &proof.record()["profile"];
    if d.caps["backend"] != "mlx"
        || profile["precision"] != d.caps["precision"]
        || profile["runtime"] != d.caps["runtime"]
        || profile["runtime_fingerprint"] != d.caps["runtime_check"]["evidence"]["fingerprint"]
        || !d.caps["variants"].as_array().is_some_and(|v| {
            v.iter().any(|p| {
                p["files_digest"] == profile["digest"] && p["variant_id"] == profile["variant"]
            })
        })
    {
        return Err(err(
            ErrorCode::Stale,
            "calibration no longer matches the approved Worker runtime or model",
        ));
    }
    Ok(proof)
}

fn merge_progress(l: &TrainingLease, body: &Value) -> Result<Value> {
    let number = |key: &str| {
        if body[key].is_null() {
            Some(0)
        } else {
            body[key].as_u64().filter(|n| *n <= MAX_SAFE_INTEGER)
        }
    };
    let invalid = || err(ErrorCode::InvalidSchema, "invalid training progress");
    let step = number("step").ok_or_else(invalid)?;
    let bytes = number("bytes").ok_or_else(invalid)?;
    let current = body["step_events"]
        .as_array()
        .and_then(|v| v.iter().max_by_key(|r| r["step"].as_u64()));
    let observed = current.and_then(|v| v["step"].as_u64()).unwrap_or(step);
    let sample = current.map_or(&body["loss"], |v| &v["loss"]);
    let total = l.manifest["training"]["local_steps"]
        .as_u64()
        .ok_or_else(invalid)?;
    if step.max(observed) > total
        || !sample.is_null()
            && (observed == 0 || sample.as_f64().is_none_or(|n| !n.is_finite() || n < 0.0))
    {
        return Err(invalid());
    }
    let old = &l.progress;
    let progress_rank = |phase: &Value| {
        [
            "PROVISIONING",
            "DOWNLOADING",
            "LOADING_MODEL",
            "TRAINING",
            "UPLOADING",
        ]
        .iter()
        .position(|p| phase == *p)
    };
    let phase = if progress_rank(&body["phase"]) > progress_rank(&old["phase"]) {
        &body["phase"]
    } else {
        &old["phase"]
    };
    let update = !sample.is_null() && observed >= old["loss_step"].as_u64().unwrap_or(0);
    Ok(
        json!({"step":step.max(observed).max(old["step"].as_u64().unwrap_or(0)),"steps":total,
        "loss":if update{sample}else{&old["loss"]},"loss_step":if update{json!(observed)}else{old["loss_step"].clone()},
        "bytes":bytes.max(old["bytes"].as_u64().unwrap_or(0)),"phase":phase}),
    )
}
