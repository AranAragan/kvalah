//! Loopback Coordinator implementation of the Node remote evaluation protocol.
use super::*;
use crate::enrollment::Device;
use control::{Control, State};
use kvalah_core::{AssignmentId, DeviceId, MAX_SAFE_INTEGER, Sha256Digest};
use kvalah_fusion::evaluation::{
    self as contract, ApprovedCalibration, Assignment, Calibration, Split, admission,
};
use kvalah_protocol::dto::{Backend, EvaluationOperation};
use kvalah_security::EvaluationScope;
use kvalah_storage::{FusionFeature, StreamLayout};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;

pub(crate) mod control;
pub(crate) mod provision;
#[cfg(test)]
mod tests;
pub use provision::EvaluationRequest;

const LEASE_MS: u64 = 90_000;
const DEADLINE_MS: u64 = 7_200_000;
const MAX_ATTEMPTS: u64 = 3;

pub(crate) fn exists(db: &Connection, table: &str) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
        [table],
        |r| r.get(0),
    )
    .map_err(sql_error)
}

pub(crate) fn active(db: &Connection, device: &DeviceId, at: u64) -> Result<bool> {
    if !exists(db, "fusion_evaluation_leases_v1")? {
        return Ok(false);
    }
    db.query_row("SELECT EXISTS(SELECT 1 FROM fusion_evaluation_leases_v1 WHERE device=? AND status='LEASED' AND expiry>?)",
        params![device.as_str(),at],|r|r.get(0)).map_err(sql_error)
}

fn training_busy(
    fusion: &Connection,
    coordinator: &Connection,
    device: &DeviceId,
    at: u64,
) -> Result<bool> {
    if coordinator.query_row("SELECT EXISTS(SELECT 1 FROM tasks WHERE device_id=? AND state='leased' AND lease_expires_at>?)",
        params![device.as_str(),at],|r|r.get::<_,bool>(0)).map_err(sql_error)? {
        return Ok(true);
    }
    if !exists(fusion, "leases")? {
        return Ok(false);
    }
    fusion
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM leases WHERE device=? AND state='leased' AND expiry>?)",
            params![device.as_str(), at],
            |r| r.get(0),
        )
        .map_err(sql_error)
}

fn record_value(value: &impl Serialize) -> Result<Value> {
    serde_json::to_value(value)
        .map_err(|_| err(ErrorCode::InvalidSchema, "invalid evaluation state"))
}

pub(crate) fn uuid() -> Result<String> {
    let mut data = random::<16>()?;
    data[6] = (data[6] & 15) | 64;
    data[8] = (data[8] & 63) | 128;
    let raw = data.iter().map(|n| format!("{n:02x}")).collect::<String>();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &raw[..8],
        &raw[8..12],
        &raw[12..16],
        &raw[16..20],
        &raw[20..]
    ))
}

pub(crate) fn safe<T: DeserializeOwned>(value: &Value) -> Result<T> {
    serde_json::from_value(value.clone())
        .map_err(|_| err(ErrorCode::InvalidSchema, "invalid evaluation identity"))
}

pub(crate) fn snapshot(tx: &Connection, id: &DeviceId, d: &Device, at: u64) -> Result<Value> {
    let signed=tx.query_row("SELECT EXISTS(SELECT 1 FROM kvalah_coordinator_heartbeat_v1 WHERE device_id=? AND session_id=?)",
        params![id.as_str(),d.session],|r|r.get::<_,bool>(0)).map_err(sql_error)?;
    let age = d.heartbeat.and_then(|last| at.checked_sub(last));
    Ok(
        json!({"id":id,"state":d.state,"online":signed&&age.is_some_and(|n| n<30_000),"heartbeat_age_ms":age,
        "status":d.status,"metrics":d.metrics,"capabilities":d.caps}),
    )
}

#[derive(Deserialize)]
struct ArtifactLayout {
    kind: String,
    #[serde(flatten)]
    layout: StreamLayout,
}

struct Lease {
    run: String,
    device: String,
    session: String,
    status: String,
    expiry: u64,
    deadline: u64,
    envelope: String,
    progress: Value,
    receipt: Option<String>,
}

fn lease(tx: &Connection, id: &str) -> Result<Lease> {
    let raw=tx.query_row("SELECT run,device,session,status,expiry,deadline,envelope,progress,receipt_sha256 FROM fusion_evaluation_leases_v1 WHERE id=?",
        [id],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get::<_,Option<String>>(7)?,r.get(8)?)))
        .optional().map_err(sql_error)?.ok_or_else(||err(ErrorCode::NotOwner,"evaluation assignment is unavailable for this Worker"))?;
    Ok(Lease {
        run: raw.0,
        device: raw.1,
        session: raw.2,
        status: raw.3,
        expiry: raw.4,
        deadline: raw.5,
        envelope: raw.6,
        progress: raw.7.map(|v| decode(&v)).transpose()?.unwrap_or_default(),
        receipt: raw.8,
    })
}

fn own(
    tx: &Connection,
    id: &str,
    device: &DeviceId,
    session: &str,
    at: u64,
    terminal: bool,
) -> Result<Lease> {
    let lease = lease(tx, id)?;
    if lease.device != device.as_str() {
        return Err(err(
            ErrorCode::NotOwner,
            "evaluation assignment is unavailable for this Worker",
        ));
    }
    if terminal && lease.status == "COMPLETE" {
        return Ok(lease);
    }
    if lease.status == "CANCELLED" || Control::read(tx, id, at)?.is_some_and(|c| c.state.terminal())
    {
        return Err(err(
            ErrorCode::Stale,
            "evaluation assignment was terminated",
        ));
    }
    if lease.status != "LEASED" || lease.expiry <= at {
        return Err(err(ErrorCode::LeaseExpired, "evaluation lease expired"));
    }
    if !terminal && lease.session != session {
        return Err(err(
            ErrorCode::Stale,
            "evaluation requires its original Worker session",
        ));
    }
    Ok(lease)
}

fn verify(
    lease: &Lease,
    id: &str,
    device: &DeviceId,
    identity: &LabIdentity,
) -> Result<Assignment> {
    let raw: Value = decode(&lease.envelope)?;
    let m = &raw["manifest"];
    let original = m["lease_expires_at"]
        .as_u64()
        .filter(|n| *n >= LEASE_MS && *n <= lease.deadline)
        .ok_or_else(|| err(ErrorCode::HashMismatch, "saved signed lease is invalid"))?;
    let assignment: AssignmentId = id.parse()?;
    let backend: Backend = safe(&m["backend"])?;
    let scope = EvaluationScope {
        device,
        assignment: &assignment,
        evaluation_id: &lease.run,
        operation: safe(&m["operation"])?,
        backend: &backend,
        model: safe(&m["model_sha256"])?,
    };
    let key = PublicIdentity::from_spki_b64(&identity.public)?;
    contract::verify_assignment(
        lease.envelope.as_bytes(),
        &key,
        &scope,
        (original - LEASE_MS).try_into()?,
        &m["memory_profile"]["runtime"],
    )
}

pub(crate) fn verified_validation(
    tx: &Connection,
    id: &str,
    identity: &LabIdentity,
) -> Result<(Value, Value)> {
    let raw = tx
        .query_row(
            "SELECT r.device,r.assignment,r.config,l.receipt_sha256,l.receipt
        FROM fusion_evaluation_runs_v1 r JOIN fusion_evaluation_leases_v1 l ON l.id=r.assignment
        WHERE r.id=? AND r.status='COMPLETE' AND l.status='COMPLETE'",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| {
            err(
                ErrorCode::NotFound,
                "completed signed Validation is unavailable",
            )
        })?;
    let device: DeviceId = raw.0.parse()?;
    let assignment = verify(&lease(tx, &raw.1)?, &raw.1, &device, identity)?;
    if assignment.split() != Split::Validation || assignment.manifest()["operation"] != "evaluate" {
        return Err(err(
            ErrorCode::ForbiddenScope,
            "only signed heldout Validation may drive the Quality Gate",
        ));
    }
    let prior: Value = decode(&raw.2)?;
    let key = prior["worker_signing_key"].as_str().ok_or_else(|| {
        err(
            ErrorCode::BadSignature,
            "missing queued Validation identity",
        )
    })?;
    if assignment.manifest()["worker_signing_key"] != key
        || sha256(&canonical(&decode::<Value>(&raw.4)?)?).to_string() != raw.3
    {
        return Err(err(
            ErrorCode::HashMismatch,
            "stored Validation signature or receipt identity differs",
        ));
    }
    let normalized =
        assignment.verify_receipt(raw.4.as_bytes(), &PublicIdentity::from_spki_b64(key)?)?;
    Ok((assignment.manifest().clone(), normalized))
}

fn approved(
    tx: &Connection,
    assignment: &Assignment,
    d: &Device,
    id: &DeviceId,
    at: Timestamp,
) -> Result<Option<(Calibration, Timestamp)>> {
    let f = assignment.manifest();
    if f["operation"] != "evaluate" {
        return Ok(None);
    }
    let profile = sha256(&canonical(&f["memory_profile"])?).to_string();
    let mut select = tx
        .prepare(
            "SELECT envelope,trusted_at FROM fusion_evaluation_calibrations_v1
        WHERE profile_key=? AND device=? AND trusted_at IS NOT NULL ORDER BY created DESC",
        )
        .map_err(sql_error)?;
    let mut rows = select
        .query(params![profile, id.as_str()])
        .map_err(sql_error)?;
    let key = PublicIdentity::from_spki_b64(&d.key)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        let saved: String = row.get(0).map_err(sql_error)?;
        let raw: Value = decode(&saved)?;
        if raw["record"]["expires_at"]
            .as_u64()
            .is_some_and(|n| n <= at.get())
        {
            continue;
        }
        let proof = contract::verify_calibration(saved.as_bytes(), &key, id.as_str(), at)?;
        if proof.profile_key().to_string() != profile {
            return Err(err(
                ErrorCode::HashMismatch,
                "approved calibration profile was changed",
            ));
        }
        return Ok(Some((
            proof,
            row.get::<_, u64>(1).map_err(sql_error)?.try_into()?,
        )));
    }
    Ok(None)
}

fn assess(
    fusion: &Connection,
    coord: &Connection,
    assignment: &Assignment,
    d: &Device,
    at: Timestamp,
    busy: bool,
    available: Option<u64>,
) -> Result<admission::Decision> {
    let device: DeviceId = safe(&assignment.manifest()["device_id"])?;
    let proof = approved(fusion, assignment, d, &device, at)?;
    let calibrated = proof.as_ref().map(|(proof, at)| ApprovedCalibration {
        proof,
        trusted_at: *at,
    });
    admission::assess(
        assignment,
        &snapshot(coord, &device, d, at.get())?,
        calibrated,
        at,
        busy,
        available,
    )
}

fn set_run(tx: &Connection, id: &str, status: &str, reason: &str, at: u64) -> Result<()> {
    tx.execute(
        "UPDATE fusion_evaluation_runs_v1 SET status=?,reason=?,updated=? WHERE id=?",
        params![status, reason, at, id],
    )
    .map_err(sql_error)?;
    Ok(())
}

fn retire(
    tx: &Connection,
    id: &str,
    lease: &Lease,
    status: &str,
    reason: &str,
    retry: bool,
    at: u64,
) -> Result<String> {
    tx.execute(
        "UPDATE fusion_evaluation_leases_v1 SET status=? WHERE id=? AND status='LEASED'",
        params![status, id],
    )
    .map_err(sql_error)?;
    let attempts: u64 = tx
        .query_row(
            "SELECT count(*) FROM fusion_evaluation_leases_v1 WHERE run=?",
            [&lease.run],
            |r| r.get(0),
        )
        .map_err(sql_error)?;
    let run = if retry && attempts < MAX_ATTEMPTS {
        "QUEUED"
    } else if status == "RESTART_REQUIRED" {
        status
    } else {
        "FAILED"
    };
    set_run(tx, &lease.run, run, reason, at)?;
    Ok(run.into())
}

fn stop_or_retry(
    tx: &Connection,
    id: &str,
    lease: &Lease,
    status: &str,
    reason: &str,
    retry: bool,
    at: u64,
) -> Result<String> {
    if let Some(mut control) = Control::read(tx, id, at)? {
        control.restart(tx, reason, at)?;
        retire(tx, id, lease, "RESTART_REQUIRED", reason, false, at)
    } else {
        retire(tx, id, lease, status, reason, retry, at)
    }
}

fn expire(tx: &Connection, at: u64) -> Result<()> {
    let mut statement=tx.prepare("SELECT l.id FROM fusion_evaluation_leases_v1 l LEFT JOIN fusion_assignment_controls_v1 c ON c.id=l.id
        WHERE l.status='LEASED' AND (l.expiry<=? OR c.hold_until<=?)").map_err(sql_error)?;
    let ids = statement
        .query_map(params![at, at], |r| r.get::<_, String>(0))
        .map_err(sql_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_error)?;
    for id in ids {
        stop_or_retry(
            tx,
            &id,
            &lease(tx, &id)?,
            "EXPIRED",
            "LEASE_EXPIRED",
            true,
            at,
        )?;
    }
    Ok(())
}

impl Coordinator {
    pub async fn enable_fusion_evaluation(&self) -> Result<()> {
        self.store
            .activate_fusion(FusionFeature::Evaluation)?
            .resolve()
            .await?;
        self.evaluation_enabled.store(true, Ordering::Release);
        Ok(())
    }

    fn evaluation_ready(&self) -> Result<()> {
        if self.evaluation_enabled.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(err(
                ErrorCode::NotFound,
                "evaluation protocol is not configured",
            ))
        }
    }

    async fn evaluation_write<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Connection, &Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.evaluation_ready()?;
        self.store
            .transaction_with_context(Store::Fusion, Store::Coordinator, move |fusion, coord| {
                op(fusion, coord)
            })?
            .resolve()
            .await
    }

    pub(super) async fn tick_evaluation(&self) -> Result<()> {
        if !self.evaluation_enabled.load(Ordering::Acquire) {
            return Ok(());
        }
        let now = self.clock.clone();
        self.evaluation_write(move |tx, _| expire(tx, now())).await
    }

    pub(crate) async fn evaluation_claim(&self, device: DeviceId, body: Value) -> Result<Value> {
        let clock = self.clock.clone();
        let identity = self.identity.clone();
        self.evaluation_write(move|tx,coordinator|{
            let d=Device::get(coordinator,&device,false)?;
            let session=d.check_session(body["session_id"].as_str())?;
            if body["protocol_version"]!=1||body["consent"]!=true||d.caps["fusion_evaluation_v1"]!=true{
                return Ok(json!({"task":null}));
            }
            let at=clock();
            let available=if body["available_bytes"].is_null(){None}else{
                Some(body["available_bytes"].as_u64().filter(|n|*n<=MAX_SAFE_INTEGER).ok_or_else(||err(ErrorCode::InvalidSchema,"invalid evaluation traffic budget"))?)
            };
            expire(tx,at)?;
            let active:Option<String>=tx.query_row("SELECT id FROM fusion_evaluation_leases_v1 WHERE device=? AND status='LEASED'",
                [device.as_str()],|r|r.get(0)).optional().map_err(sql_error)?;
            if let Some(id)=active {
                let old=lease(tx,&id)?;
                if old.session==session {return Ok(json!({"task":null}));}
                stop_or_retry(tx,&id,&old,"EXPIRED","SESSION_SUPERSEDED",true,at)?;
            }
            let calibration_ids = body.get("calibration_ids").map(safe::<Vec<Sha256Digest>>).transpose()?;
            if calibration_ids.as_ref().is_some_and(|ids| ids.len() > 16) {
                return Err(err(ErrorCode::InvalidSchema, "too many Evaluation preflight identities"));
            }
            let context = body.get("evaluation_context").map(safe::<u16>).transpose()?;
            if context.is_some_and(|context| !matches!(context, 256 | 512)) {
                return Err(err(ErrorCode::InvalidSchema, "unsupported strict Evaluation context"));
            }
            let approved = |response: Value| -> Result<Value> {
                let Some(ids) = calibration_ids.as_ref() else { return Ok(response) };
                let mut response = response;
                let mut select = tx.prepare(
                    "SELECT envelope FROM fusion_evaluation_calibrations_v1
                     WHERE id=? AND device=? AND trusted_at IS NOT NULL AND trusted_at>0 AND trusted_at<=?"
                ).map_err(sql_error)?;
                let key = PublicIdentity::from_spki_b64(&d.key)?;
                let mut matched = Vec::new();
                for id in ids {
                    let row: Option<String> = select.query_row(params![id.to_string(),device.as_str(),at],|r| r.get(0))
                        .optional().map_err(sql_error)?;
                    if let Some(encoded) = row
                        && let Ok(proof) = contract::verify_calibration(encoded.as_bytes(), &key, device.as_str(), at.try_into()?)
                        && proof.id() == *id
                        && proof.record()["profile"]["hardware"] == d.caps["evaluation_hardware"]
                    {
                        matched.push(id);
                    }
                }
                response["approved_calibration_ids"] = json!(matched);
                Ok(response)
            };
            let queued=tx.query_row("SELECT id,config FROM fusion_evaluation_runs_v1 WHERE device=? AND status='QUEUED'
                ORDER BY CASE WHEN ?2 AND json_extract(config,'$.operation')='preflight' THEN 0 ELSE 1 END,created,rowid LIMIT 1",
                params![device.as_str(),calibration_ids.is_some()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional().map_err(sql_error)?;
            let Some((run,raw))=queued else {return approved(json!({"task":null}));};
            let config:Value=decode(&raw)?;
            if config["backend"]!=body["backend"]||config["model_sha256"]!=body["model_sha256"]{
                return approved(json!({"task":null,"decision":{"code":"MODEL_DIGEST_MISMATCH"}}));
            }
            if config["worker_signing_key"]!=d.key {
                return Err(err(ErrorCode::BadSignature,"evaluation Worker identity changed"));
            }
            let id=uuid()?;
            let assignment=prepare(config,&d,&run,&id,at)?;
            if context.is_some_and(|context| assignment.manifest()["context"] != json!(context)) {
                return approved(json!({"task":null,"decision":{"code":"CONTEXT_UNSUPPORTED"}}));
            }
            let decision=assess(tx,coordinator,&assignment,&d,at.try_into()?,training_busy(tx,coordinator,&device,at)?,available)?;
            if decision.code.is_some(){return approved(json!({"task":null,"decision":decision}));}
            if let Some(ids) = calibration_ids.as_ref()
                && assignment.manifest()["operation"] == "evaluate"
                && !decision.required["calibration_id"].as_str()
                    .and_then(|value| value.parse().ok())
                    .is_some_and(|id| ids.contains(&id))
            {
                return approved(json!({"task":null,"decision":{"code":"EVALUATION_PREFLIGHT_REQUIRED"}}));
            }
            let transfer = assignment.manifest()["artifacts"].as_array().into_iter().flatten()
                .filter_map(|part| part["bytes"].as_u64()).fold(0_u64, u64::saturating_add);
            if d.network_quality(at).cannot_finish(kvalah_scheduler::NetworkUse::Evaluation, transfer, DEADLINE_MS) {
                return approved(json!({"task":null,"decision":{"code":"NETWORK_TRANSFER_BUDGET"}}));
            }
            let mut f=assignment.manifest().clone();
            f["memory_requirements"]=decision.required;
            let signature=identity.sign(&f)?;
            let envelope=json!({"manifest":f,"signature":signature});
            tx.execute("INSERT INTO fusion_evaluation_leases_v1(id,run,device,session,status,expiry,deadline,envelope,progress)
                VALUES (?,?,?,?,'LEASED',?,?,?,?)",params![id,run,device.as_str(),session,at+LEASE_MS,at+DEADLINE_MS,
                record(&envelope)?,record(&json!({"phase":"DOWNLOADING","rows":0,"pass":null}))?]).map_err(sql_error)?;
            if !f["runtime_evidence"].is_null(){Control::create(tx,&id,&device,"evaluation",at)?;}
            tx.execute("UPDATE fusion_evaluation_runs_v1 SET status='RUNNING',assignment=?,reason=NULL,updated=? WHERE id=?",
                params![id,at,run]).map_err(sql_error)?;
            approved(json!({"task":envelope,"public_key":identity.public}))
        }).await
    }

    pub(crate) async fn evaluation_status(
        &self,
        device: DeviceId,
        id: String,
        session: Option<String>,
    ) -> Result<Value> {
        let clock = self.clock.clone();
        let identity = self.identity.clone();
        self.evaluation_write(move |tx, coordinator| {
            let d = Device::get(coordinator, &device, false)?;
            let session = d.check_session(session.as_deref())?;
            let mut l = lease(tx, &id)?;
            if l.device != device.as_str() {
                return Err(err(
                    ErrorCode::NotOwner,
                    "evaluation assignment is unavailable for this Worker",
                ));
            }
            let at = clock();
            if l.status == "LEASED"
                && (l.expiry <= at
                    || Control::read(tx, &id, at)?.is_some_and(|c| c.state == State::RestartRequired))
            {
                stop_or_retry(tx, &id, &l, "EXPIRED", "LEASE_EXPIRED", true, at)?;
                l = lease(tx, &id)?;
            }
            let mut response = ack(&id, &l.run, l.receipt.as_deref(), &l.status);
            if l.status == "RESTART_REQUIRED" {
                let revision = Control::read(tx, &id, at)?
                    .and_then(|c| c.evaluation_restart_revision(&device))
                    .ok_or_else(|| err(ErrorCode::HashMismatch, "missing evaluation restart record"))?;
                let assignment = verify(&l, &id, &device, &identity)?;
                let f = assignment.manifest();
                if f["worker_signing_key"] != d.key || l.receipt.is_some() {
                    return Err(err(ErrorCode::Conflict, "evaluation restart scope has changed"));
                }
                let manifest = json!({
                    "format":"kvalah-expert-fusion/v1","kind":"evaluation-retirement/v1",
                    "status":"RESTART_REQUIRED","device_id":device,"session_id":session,
                    "assignment_id":id,"evaluation_id":l.run,"control_revision":revision,
                    "assignment_sha256":sha256(&canonical(f)?),"assignment_generation":f["lease_expires_at"],
                });
                response["retirement"] = json!({"signature":identity.sign(&manifest)?,"manifest":manifest});
            }
            Ok(response)
        })
        .await
    }

    pub(crate) async fn evaluation_renew(
        &self,
        device: DeviceId,
        id: String,
        body: Value,
    ) -> Result<Value> {
        let clock = self.clock.clone();
        let identity = self.identity.clone();
        self.evaluation_write(move |tx, coordinator| {
            let at = clock();
            let d = Device::get(coordinator, &device, false)?;
            let session = d.check_session(body["session_id"].as_str())?;
            let l = lease(tx, &id)?;
            let mut control = if l.device == device.as_str() && l.session == session {
                Control::read(tx, &id, at)?
            } else {
                None
            };
            if control.as_ref().is_some_and(|c| c.state.terminal()) {
                return Ok(json!({"expires":l.expiry,"control":control}));
            }
            let l = own(tx, &id, &device, session, at, false)?;
            let a = verify(&l, &id, &device, &identity)?;
            if a.manifest()["evaluation_hardware"] != d.caps["evaluation_hardware"] {
                return Err(err(
                    ErrorCode::RuntimeMismatch,
                    "evaluation hardware changed during lease",
                ));
            }
            let progress = a.progress(&body)?;
            let rows = progress["rows"].as_u64().unwrap_or_default();
            let saved = l.progress["rows"].as_u64().unwrap_or_default();
            let expires = (at + LEASE_MS).min(l.deadline);
            tx.execute(
                "UPDATE fusion_evaluation_leases_v1 SET expiry=?,progress=? WHERE id=?",
                params![
                    expires,
                    record(if rows < saved { &l.progress } else { &progress })?,
                    id
                ],
            )
            .map_err(sql_error)?;
            let mut reply = json!({"expires":expires});
            if let Some(c) = control.take() {
                reply["control"] = c.boundary(tx, &body["boundary"], at, || {
                    Ok(assess(
                        tx,
                        coordinator,
                        &a,
                        &d,
                        at.try_into()?,
                        training_busy(tx, coordinator, &device, at)?,
                        None,
                    )?
                    .code)
                })?;
            }
            Ok(reply)
        })
        .await
    }

    pub(crate) async fn evaluation_release(
        &self,
        device: DeviceId,
        id: String,
        body: Value,
    ) -> Result<Value> {
        let clock = self.clock.clone();
        self.evaluation_write(move |tx, coordinator| {
            let at = clock();
            let d = Device::get(coordinator, &device, false)?;
            let session = d.check_session(body["session_id"].as_str())?;
            let l = own(tx, &id, &device, session, at, false)?;
            let reason = if body["reason"].is_string() {
                text(&body["reason"], 100)
            } else {
                "WORKER_STOPPED".to_owned()
            };
            let retry = matches!(
                reason.as_str(),
                "WORKER_STOPPED"
                    | "UNAVAILABLE"
                    | "RESOURCE_POLICY_BLOCKED"
                    | "TELEMETRY_STALE"
                    | "INSUFFICIENT_VRAM"
                    | "INSUFFICIENT_RAM"
                    | "TRAFFIC_CAP"
            );
            let run = stop_or_retry(tx, &id, &l, "RELEASED", &reason, retry, at)?;
            Ok(json!({"status":run}))
        })
        .await
    }

    pub(crate) async fn evaluation_part(
        &self,
        device: DeviceId,
        id: String,
        hash: Sha256Digest,
        session: Option<String>,
    ) -> Result<Vec<u8>> {
        let clock = self.clock.clone();
        let identity = self.identity.clone();
        let (file, layout, index) = self
            .evaluation_write(move |tx, coordinator| {
                let d = Device::get(coordinator, &device, false)?;
                let session = d.check_session(session.as_deref())?;
                let l = own(tx, &id, &device, session, clock(), false)?;
                let assignment = verify(&l, &id, &device, &identity)?;
                for artifact in safe::<Vec<ArtifactLayout>>(&assignment.manifest()["artifacts"])? {
                    if let Some(index) = artifact.layout.parts.iter().position(|p| p.sha256 == hash)
                    {
                        let weights = artifact.kind == "checkpoint"
                            && tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM weight_files WHERE hash=?)",
                                    [artifact.layout.sha256.to_string()],
                                    |r| r.get::<_, bool>(0),
                                )
                                .map_err(sql_error)?;
                        return Ok((weights, artifact.layout, index));
                    }
                }
                Err(err(
                    ErrorCode::ForbiddenScope,
                    "part is outside this evaluation assignment",
                ))
            })
            .await?;
        let ticket = if file {
            self.store.fusion_weights()?
        } else {
            self.store.fusion_cas()?
        };
        let cas = ticket.resolve().await?;
        tokio::task::spawn_blocking(move || cas.read_part(&layout, index))
            .await
            .map_err(|_| err(ErrorCode::Unavailable, "evaluation artifact reader stopped"))?
    }

    pub(crate) async fn evaluation_receipt(
        &self,
        device: DeviceId,
        id: String,
        body: Value,
    ) -> Result<Value> {
        let clock = self.clock.clone();
        let identity = self.identity.clone();
        self.evaluation_write(move|tx,coordinator|{
            let at=clock();
            let d=Device::get(coordinator,&device,false)?;
            let session=d.check_session(body["session_id"].as_str())?;
            let l=own(tx,&id,&device,session,at,true)?;
            let envelope=&body["envelope"];
            let blob=canonical(envelope)?;
            let key=PublicIdentity::from_spki_b64(&d.key)?;
            let proof=kvalah_security::verify_envelope(&blob,&key)?;
            if proof.kind()!=&kvalah_security::EnvelopeKind::Record{
                return Err(err(ErrorCode::BadSignature,"expected a signed evaluation receipt"));
            }
            let digest=sha256(&blob).to_string();
            if l.status=="COMPLETE"{
                if l.receipt.as_deref()!=Some(&digest){return Err(err(ErrorCode::DuplicateDifferent,"evaluation receipt differs from the committed receipt"));}
                return Ok(ack(&id,&l.run,Some(&digest),"COMPLETE"));
            }
            let assignment=verify(&l,&id,&device,&identity)?;
            let blob=String::from_utf8(blob).map_err(|_|err(ErrorCode::InvalidSchema,"invalid evaluation receipt"))?;
            let preflight=assignment.manifest()["operation"]=="preflight";
            let result=if preflight{
                let checked=assignment.verify_preflight(blob.as_bytes(),&key,at.try_into()?)?;
                tx.execute("INSERT OR IGNORE INTO fusion_evaluation_calibrations_v1 (id,profile_key,device,envelope,created,assignment) VALUES (?,?,?,?,?,?)",
                    params![checked.id().to_string(),checked.profile_key().to_string(),device.as_str(),blob,at,id]).map_err(sql_error)?;
                json!({"status":"CALIBRATED","calibration_id":checked.id(),"samples":checked.record()["samples"]})
            }else{assignment.verify_receipt(blob.as_bytes(),&key)?};
            tx.execute("UPDATE fusion_evaluation_leases_v1 SET status='COMPLETE',receipt_sha256=?,receipt=? WHERE id=?",
                params![digest,blob,id]).map_err(sql_error)?;
            let result=record(&result)?;
            let test=!preflight&&assignment.split()==Split::Test;
            if test {
                tx.execute("INSERT INTO fusion_remote_test_results_v1 VALUES (?,?)",params![l.run,result]).map_err(sql_error)?;
            }
            tx.execute("UPDATE fusion_evaluation_runs_v1 SET status='COMPLETE',result=?,reason=NULL,updated=? WHERE id=?",
                params![(!test).then_some(result),at,l.run]).map_err(sql_error)?;
            Ok(ack(&id,&l.run,Some(&digest),"COMPLETE"))
        }).await
    }

    pub async fn trust_evaluation_calibration(
        &self,
        id: Sha256Digest,
        trusted: bool,
    ) -> Result<Value> {
        let clock = self.clock.clone();
        self.evaluation_write(move|tx,coordinator|{
            let at=clock();
            let digest=id.to_string();
            let saved=tx.query_row("SELECT device,envelope,trusted_at FROM fusion_evaluation_calibrations_v1 WHERE id=?",
                [&digest],|r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<u64>>(2)?)))
                .optional().map_err(sql_error)?.ok_or_else(||err(ErrorCode::NotFound,"evaluation calibration not found"))?;
            if trusted{
                let device:DeviceId=saved.0.parse()?;
                let d=Device::get(coordinator,&device,false)?;
                let verified=contract::verify_calibration(saved.1.as_bytes(),&PublicIdentity::from_spki_b64(&d.key)?,device.as_str(),at.try_into()?)?;
                if verified.id()!=id{return Err(err(ErrorCode::HashMismatch,"evaluation calibration identity differs"));}
            }
            let timestamp=trusted.then(||saved.2.unwrap_or(at));
            tx.execute("UPDATE fusion_evaluation_calibrations_v1 SET trusted_at=? WHERE id=?",params![timestamp,digest]).map_err(sql_error)?;
            Ok(json!({"id":id,"trusted_at":timestamp}))
        }).await
    }

    pub async fn control_evaluation(
        &self,
        id: String,
        device: DeviceId,
        action: String,
    ) -> Result<Value> {
        let clock = self.clock.clone();
        self.evaluation_write(move|tx,coord|{
            let at=clock();
            let d=Device::get(coord,&device,false)?;
            let l=own(tx,&id,&device,d.session.as_deref().unwrap_or_default(),at,false)?;
            let mut c=Control::read(tx,&id,at)?.ok_or_else(||err(ErrorCode::NotFound,"evaluation control not available"))?;
            c.command(tx,&action,at)?;
            if c.state==State::Cancelled{
                tx.execute("UPDATE fusion_evaluation_leases_v1 SET status='CANCELLED' WHERE id=? AND status='LEASED'",[id]).map_err(sql_error)?;
                set_run(tx,&l.run,"CANCELLED","ADMIN_CANCELLED",at)?;
            }
            record_value(&c)
        }).await
    }
}

fn ack(id: &str, run: &str, receipt: Option<&str>, state: &str) -> Value {
    json!({"status":state,"assignment_id":id,"evaluation_id":run,"receipt_sha256":receipt})
}

fn prepare(mut f: Value, d: &Device, run: &str, assignment: &str, at: u64) -> Result<Assignment> {
    if !f.is_object()
        || !matches!(
            safe::<EvaluationOperation>(&f["operation"])?,
            EvaluationOperation::Evaluate | EvaluationOperation::Preflight
        )
    {
        return Err(err(
            ErrorCode::InvalidSchema,
            "invalid evaluation operation",
        ));
    }
    f["format"] = json!("kvalah-expert-fusion/v1");
    f["kind"] = json!("evaluation-only");
    f["protocol_version"] = json!(1);
    f["assignment_id"] = json!(assignment);
    f["evaluation_id"] = json!(run);
    f["lease_expires_at"] = json!((at + LEASE_MS).min(MAX_SAFE_INTEGER));
    f["expiration"] = json!((at + DEADLINE_MS).min(MAX_SAFE_INTEGER));
    // The previously pinned identity is used for parsing. Admission compares
    // the current heartbeat to that identity before any assignment is issued.
    let runtime = f["memory_profile"]
        .get("runtime")
        .unwrap_or(&d.caps["runtime"])
        .clone();
    Assignment::prepare(f, &runtime)
}
