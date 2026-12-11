//! Coordinator-owned assignments for the enrolled Worker's read-only Storage lane.
use super::*;
use crate::{enrollment::Device, evaluation::uuid};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http::{HeaderMap, Response, header};
use kvalah_core::{AssignmentId, DeviceId, SessionId, Sha256Digest};
use kvalah_security::{EnvelopeKind, verify_envelope};
use kvalah_storage::{
    Artifact, StreamLayout,
    delivery::{
        Binding, FORMAT, GRANT_KIND, Grant, JOB_KIND, Job, MAX_BYTES, Window, enforce_part_ceiling,
        part_buffer_bytes, planned_chunk,
    },
};
use kvalah_transport::{CancellationToken, PART_READ_LIMIT, server::TransferAuthority};
use serde::de::DeserializeOwned;
use serde_json::json;
use std::{collections::VecDeque, fs::File, time::Duration};

const EVENT_WINDOW: usize = 8192;
const EVENT_PAGE_LIMIT: usize = 256;

fn part_window_ms(grant_ms: u64) -> u64 {
    grant_ms.min(PART_READ_LIMIT.as_millis() as u64)
}

fn signed_budget(tx: &Connection, id: &DeviceId, device: &Device, now: u64) -> Result<Option<u64>> {
    let signed_at: Option<u64> = tx.query_row(
        "SELECT signed_at FROM kvalah_coordinator_heartbeat_v1 WHERE device_id=? AND session_id=?",
        params![id.as_str(), device.session],
        |row| row.get(0),
    ).optional().map_err(sql_error)?;
    let fresh = device
        .heartbeat
        .is_some_and(|at| now.checked_sub(at).is_some_and(|age| age < 30_000))
        && signed_at.is_some_and(|at| now.abs_diff(at) < 30_000);
    Ok(if fresh {
        device.metrics["traffic_remaining"].as_u64()
    } else {
        None
    })
}

pub(super) struct Service {
    listener: Mutex<Option<(Sha256Digest, Option<u64>)>>,
    active: Mutex<HashMap<DeviceId, Active>>,
    journal: Mutex<EventJournal>,
}

struct EventJournal {
    epoch: String,
    events: VecDeque<Value>,
    cursor: u64,
}

impl EventJournal {
    fn new(epoch: String) -> Self {
        Self {
            epoch,
            events: VecDeque::new(),
            cursor: 0,
        }
    }

    fn push(&mut self, mut event: Value) {
        self.cursor += 1;
        event["journal_seq"] = json!(self.cursor);
        if self.events.len() == EVENT_WINDOW {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    fn page(&self, epoch: Option<&str>, after: u64, limit: usize) -> Value {
        let oldest = self.cursor + 1 - self.events.len() as u64;
        let same_epoch = epoch.map_or(after == 0, |current| current == self.epoch);
        let gap = !same_epoch || after > self.cursor || after.saturating_add(1) < oldest;
        let events = if gap {
            Vec::new()
        } else {
            self.events
                .iter()
                .skip((after + 1 - oldest) as usize)
                .take(limit.clamp(1, EVENT_PAGE_LIMIT))
                .collect::<Vec<_>>()
        };
        json!({"epoch":self.epoch,"oldest":oldest,"latest":self.cursor,"gap":gap,"events":events})
    }
}

struct Active {
    assignment: AssignmentId,
    session: SessionId,
    generation: u64,
    cancel: CancellationToken,
}

impl Service {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            listener: Mutex::default(),
            active: Mutex::default(),
            journal: Mutex::new(EventJournal::new(uuid()?)),
        })
    }

    pub(super) fn bind(&self, pin: Sha256Digest, part_ceiling: Option<u64>) {
        *self.listener.lock().unwrap() = Some((pin, part_ceiling));
    }

    pub(super) fn bound(&self) -> bool {
        self.listener.lock().unwrap().is_some()
    }

    fn pin(&self) -> Result<Sha256Digest> {
        self.listener
            .lock()
            .unwrap()
            .map(|(pin, _)| pin)
            .ok_or_else(|| {
                err(
                    ErrorCode::Unavailable,
                    "Storage requires an active TLS listener",
                )
            })
    }

    fn part_ceiling(&self) -> Option<u64> {
        self.listener
            .lock()
            .unwrap()
            .and_then(|(_, ceiling)| ceiling)
    }

    pub(super) fn close_device(&self, device: &DeviceId) {
        if let Some(active) = self.active.lock().unwrap().remove(device) {
            active.cancel.cancel();
        }
    }

    fn permit(&self, grant: &Grant, now: u64) -> TransferAuthority {
        let mut active = self.active.lock().unwrap();
        let entry = active
            .entry(grant.binding.device.clone())
            .or_insert_with(|| Active {
                assignment: grant.binding.id.clone(),
                session: grant.session.clone(),
                generation: grant.generation,
                cancel: CancellationToken::new(),
            });
        if entry.assignment != grant.binding.id
            || entry.session != grant.session
            || entry.generation != grant.generation
        {
            entry.cancel.cancel();
            *entry = Active {
                assignment: grant.binding.id.clone(),
                session: grant.session.clone(),
                generation: grant.generation,
                cancel: CancellationToken::new(),
            };
        }
        TransferAuthority::new(
            Duration::from_millis(grant.expires - now),
            entry.cancel.clone(),
        )
    }

    fn record(&self, event: Value) {
        self.journal.lock().unwrap().push(event);
    }
}

struct State {
    job: Job,
    status: String,
    grant_ms: u64,
    lease_ms: u64,
    session: Option<SessionId>,
    lease_expires: u64,
    generation: u64,
    sequence: u64,
    finished_at: Option<u64>,
}

fn field<T: DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value)
        .map_err(|_| err(ErrorCode::InvalidSchema, "invalid Storage request"))
}

fn load(tx: &Connection, id: &AssignmentId) -> Result<State> {
    let (
        binding,
        layout,
        status,
        deadline,
        first_lease_expires,
        grant_ms,
        lease_ms,
        session,
        lease_expires,
        generation,
        sequence,
        finished_at,
    ) = tx
        .query_row(
            "SELECT j.binding,r.layout,j.state,j.deadline,j.first_lease,j.grant_ms,j.lease_ms,
         j.session_id,j.lease_expires,j.generation,j.sequence,j.finished_at
         FROM kvalah_storage_jobs_v1 j JOIN kvalah_storage_replicas_v1 r
           ON j.artifact=r.artifact AND j.layout_digest=r.layout_digest WHERE j.id=?",
            [id.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                ))
            },
        )
        .map_err(sql_error)?;
    let job = Job {
        binding: decode(&binding)?,
        first_lease_expires,
        deadline,
        layout: decode(&layout)?,
    };
    Ok(State {
        job,
        status,
        grant_ms,
        lease_ms,
        session: session.as_deref().map(str::parse).transpose()?,
        lease_expires,
        generation,
        sequence,
        finished_at,
    })
}

impl State {
    fn owner(&self, id: &DeviceId, device: &Device, peer: Sha256Digest) -> Result<()> {
        let key = PublicIdentity::from_spki_b64(&device.key)?.digest();
        if self.job.binding.device != *id
            || self.job.binding.device_key != key
            || self.job.binding.peer != peer
        {
            return Err(err(
                ErrorCode::NotOwner,
                "Storage assignment owner or peer differs",
            ));
        }
        Ok(())
    }

    fn live(&self, now: u64) -> Result<()> {
        if self.status == "cancelled" {
            return Err(err(ErrorCode::Stopped, "Storage assignment was cancelled"));
        }
        if self.status == "expired"
            || now >= self.job.deadline
            || self.status == "active" && now >= self.lease_expires
        {
            return Err(err(
                ErrorCode::LeaseExpired,
                "Storage assignment lease expired",
            ));
        }
        if self.status != "active" && self.status != "pending" {
            return Err(err(ErrorCode::Conflict, "Storage assignment is closed"));
        }
        Ok(())
    }

    fn execution_live(&self, now: u64) -> Result<()> {
        self.live(now)?;
        if self.status != "active" {
            return Err(err(
                ErrorCode::LeaseExpired,
                "Storage assignment requires a new grant",
            ));
        }
        Ok(())
    }

    fn receipt(&self) -> Value {
        json!({"state":"completed","id":self.job.binding.id,
            "artifact":self.job.binding.artifact,"layout":self.job.binding.layout,
            "bytes":self.job.layout.bytes,"finished_at":self.finished_at,
            "generation":self.generation,"sequence":self.sequence})
    }
}

fn session(
    tx: &Connection,
    id: &DeviceId,
    device: &Device,
    requested: Option<&str>,
    now: u64,
) -> Result<SessionId> {
    let session: SessionId = device.check_session(requested)?.parse()?;
    let checked: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM kvalah_coordinator_heartbeat_v1
        WHERE device_id=? AND session_id=?)",
            params![id.as_str(), session.as_str()],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if device
        .heartbeat
        .is_none_or(|heartbeat| now.checked_sub(heartbeat).is_none_or(|age| age >= 30_000))
        || !checked
        || device.caps["storage_delivery_v1"] != true
        || device.status["drain"] == true
    {
        return Err(err(
            ErrorCode::ForbiddenScope,
            "Storage capability or current heartbeat required",
        ));
    }
    Ok(session)
}

fn expire(tx: &Connection, now: u64) -> Result<()> {
    tx.execute(
        "UPDATE kvalah_storage_jobs_v1 SET state='expired',finished_at=?
         WHERE state IN ('pending','active') AND deadline<=?",
        params![now, now],
    )
    .map_err(sql_error)?;
    // Keep the immutable job, first lease and fencing counters. Clearing the
    // session makes a new claim allocate a generation even on the same session.
    tx.execute(
        "UPDATE kvalah_storage_jobs_v1 SET state='pending',session_id=NULL
         WHERE state='active' AND lease_expires<=?",
        [now],
    )
    .map_err(sql_error)?;
    Ok(())
}

fn sign(authority: &LabIdentity, kind: &str, payload: &impl Serialize) -> Result<Value> {
    let manifest = json!({"format":FORMAT,"kind":kind,"payload":payload});
    Ok(json!({"signature":authority.sign(&manifest)?,"manifest":manifest}))
}

fn issue(tx: &Connection, state: &mut State, session: SessionId, now: u64) -> Result<Grant> {
    state.live(now)?;
    if state.session.as_ref() != Some(&session) {
        state.generation += 1;
    }
    state.sequence += 1;
    state.lease_expires = (now + state.lease_ms).min(state.job.deadline);
    if state.job.first_lease_expires == 0 {
        state.job.first_lease_expires = state.lease_expires;
    }
    let expires = (now + state.grant_ms).min(state.lease_expires);
    tx.execute(
        "UPDATE kvalah_storage_jobs_v1 SET state='active',first_lease=?,lease_expires=?,
         session_id=?,generation=?,sequence=? WHERE id=?",
        params![
            state.job.first_lease_expires,
            state.lease_expires,
            session.as_str(),
            state.generation,
            state.sequence,
            state.job.binding.id.as_str()
        ],
    )
    .map_err(sql_error)?;
    Ok(Grant {
        binding: state.job.binding.clone(),
        session,
        generation: state.generation,
        sequence: state.sequence,
        issued: now,
        expires,
        lease_expires: state.lease_expires,
    })
}

fn grant_event(service: &Service, grant: &Grant) {
    service.record(
        json!({"event":"grant_issued","id":grant.binding.id,"at":grant.issued,
        "expires":grant.expires,"lease_expires":grant.lease_expires,
        "generation":grant.generation,"sequence":grant.sequence,"layout":grant.binding.layout}),
    );
}

impl Coordinator {
    pub async fn publish_planned_storage(
        &self,
        file: File,
        window: Window,
        goodput_bytes_s: Option<u64>,
        overhead_ms: u64,
    ) -> Result<Value> {
        let bytes = file
            .metadata()
            .map_err(|_| err(ErrorCode::Unavailable, "Storage source is unavailable"))?
            .len();
        let ceiling = self.storage_delivery.part_ceiling();
        window.validate()?;
        let read_window = Window {
            grant_ms: part_window_ms(window.grant_ms),
            ..window
        };
        let chunk = planned_chunk(bytes, read_window, goodput_bytes_s, ceiling, overhead_ms)?;
        enforce_part_ceiling(bytes.min(chunk), read_window.grant_ms, ceiling)?;
        self.publish_storage_layout(file, chunk, Some(bytes)).await
    }

    /// Publish through the fenced CAS before advertising the precise layout.
    pub async fn publish_storage(&self, file: File, chunk_bytes: u64) -> Result<Value> {
        self.publish_storage_layout(file, chunk_bytes, None).await
    }

    async fn publish_storage_layout(
        &self,
        mut file: File,
        chunk_bytes: u64,
        planned_size: Option<u64>,
    ) -> Result<Value> {
        let (layout, file) = tokio::task::spawn_blocking(move || {
            StreamLayout::index_with_parts(&mut file, MAX_BYTES, chunk_bytes)
                .map(|layout| (layout, file))
        })
        .await
        .map_err(|_| err(ErrorCode::Unavailable, "Storage indexer stopped"))??;
        let artifact = layout.sha256;
        let geometry = layout.digest()?;
        let bytes = layout.bytes;
        if planned_size.is_some_and(|size| size != bytes) {
            return Err(err(
                ErrorCode::HashMismatch,
                "Storage source size changed after planning",
            ));
        }
        self.store
            .publish_coordinator(
                Artifact {
                    sha256: artifact,
                    bytes,
                },
                "storage".into(),
                self.now(),
                file,
            )?
            .resolve()
            .await?;
        let descriptor = record(&layout)?;
        self.write(move |tx| {
            tx.execute("INSERT OR IGNORE INTO kvalah_storage_replicas_v1 VALUES (?,?,?)",
                params![artifact.to_string(), geometry.to_string(), descriptor]).map_err(sql_error)?;
            Ok(json!({"artifact":artifact,"layout":geometry,"bytes":bytes,"chunk_bytes":chunk_bytes,
                "parts":layout.parts.len()}))
        }).await
    }

    pub async fn enqueue_storage(
        &self,
        device: DeviceId,
        artifact: Sha256Digest,
        layout: Sha256Digest,
        window: Window,
    ) -> Result<Value> {
        window.validate()?;
        let peer = self.storage_delivery.pin()?;
        let ceiling = self.storage_delivery.part_ceiling();
        let clock = self.clock.clone();
        let project = self.identity.project.clone();
        let id: AssignmentId = uuid()?.parse()?;
        self.write(move |tx| {
            let now = clock();
            expire(tx, now)?;
            let enrolled = Device::get(tx, &device, false)?;
            let remaining = signed_budget(tx, &device, &enrolled, now)?;
            let key = PublicIdentity::from_spki_b64(&enrolled.key)?.digest();
            let exact = tx
                .query_row(
                    "SELECT layout FROM kvalah_storage_replicas_v1
                WHERE artifact=? AND layout_digest=?",
                    params![artifact.to_string(), layout.to_string()],
                    |r| r.get::<_, String>(0),
                )
                .map_err(sql_error)?;
            let descriptor: StreamLayout = decode(&exact)?;
            if descriptor.sha256 != artifact || descriptor.digest()? != layout {
                return Err(err(
                    ErrorCode::HashMismatch,
                    "Storage replica layout changed",
                ));
            }
            enforce_part_ceiling(
                descriptor.chunk_bytes.min(descriptor.bytes),
                part_window_ms(window.grant_ms),
                ceiling,
            )?;
            let pending: u32 = tx.query_row(
                "SELECT COUNT(*) FROM kvalah_storage_jobs_v1 WHERE device_id=? AND state='pending'",
                [device.as_str()],
                |row| row.get(0),
            ).map_err(sql_error)?;
            if pending >= 32 {
                return Err(err(
                    ErrorCode::Conflict,
                    "The device's Storage queue is full",
                ));
            }
            let binding = Binding {
                id: id.clone(),
                device,
                device_key: key,
                project,
                peer,
                artifact,
                layout,
            };
            let deadline = now + window.job_ms;
            tx.execute(
                "INSERT INTO kvalah_storage_jobs_v1(id,device_id,artifact,layout_digest,binding,
                state,deadline,grant_ms,lease_ms) VALUES (?,?,?,?,?,'pending',?,?,?)",
                params![
                    id.as_str(),
                    binding.device.as_str(),
                    artifact.to_string(),
                    layout.to_string(),
                    record(&binding)?,
                    deadline,
                    window.grant_ms,
                    window.lease_ms
                ],
            )
            .map_err(sql_error)?;
            Ok(json!({"id":id,"deadline":deadline,"bytes":descriptor.bytes,
                "admission":{"reason":remaining.is_none().then_some("STALE"),
                    "full_payload_bytes":descriptor.bytes,"remaining_bytes":remaining}}))
        })
        .await
    }

    pub async fn storage_status(&self, id: AssignmentId) -> Result<Value> {
        let clock = self.clock.clone();
        self.write(move |tx| {
            let now = clock();
            expire(tx, now)?;
            let state = load(tx, &id)?;
            let device = Device::get(tx, &state.job.binding.device, true);
            let admission = if matches!(state.status.as_str(), "pending" | "active") {
                match device {
                    Ok(device) => {
                        let remaining = signed_budget(tx, &state.job.binding.device, &device, now)?;
                        let storage = &device.metrics["storage_delivery"];
                        if let Some(remaining) = remaining {
                            if storage["id"].as_str() == Some(id.as_str()) {
                                json!({"phase":storage["phase"],"reason":storage["error"],
                                    "budget":storage["budget"],"remaining_bytes":remaining})
                            } else {
                                json!({"remaining_bytes":remaining})
                            }
                        } else {
                            json!({"reason":"STALE","remaining_bytes":null})
                        }
                    }
                    Err(error) if error.code == ErrorCode::Revoked => json!({"reason":"REVOKED"}),
                    Err(error) => return Err(error),
                }
            } else { Value::Null };
            let state_name = if state.status == "pending" && state.generation > 0 {
                "paused"
            } else {
                &state.status
            };
            Ok(json!({"id":id,"state":state_name,"artifact":state.job.binding.artifact,
                "layout":state.job.binding.layout,"bytes":state.job.layout.bytes,"deadline":state.job.deadline,
                "first_lease_expires":state.job.first_lease_expires,"lease_expires":state.lease_expires,
                "generation":state.generation,"sequence":state.sequence,"finished_at":state.finished_at,
                "admission":admission}))
        }).await
    }

    pub fn storage_observations(&self) -> Value {
        json!(self.storage_delivery.journal.lock().unwrap().events)
    }

    pub fn storage_observation_page(&self, epoch: Option<&str>, after: u64, limit: usize) -> Value {
        self.storage_delivery
            .journal
            .lock()
            .unwrap()
            .page(epoch, after, limit)
    }

    pub async fn cancel_storage(&self, id: AssignmentId) -> Result<Value> {
        let service = self.storage_delivery.clone();
        let clock = self.clock.clone();
        let (reply, at) = self
            .write(move |tx| {
                let at = clock();
                let job = load(tx, &id)?;
                if job.status == "cancelled" {
                    return Ok((
                        json!({"id":id,"state":"cancelled","at":job.finished_at}),
                        None,
                    ));
                }
                job.live(at)?;
                tx.execute(
                    "UPDATE kvalah_storage_jobs_v1 SET state='cancelled',finished_at=? WHERE id=?",
                    params![at, id.as_str()],
                )
                .map_err(sql_error)?;
                if job.status == "active" {
                    service.close_device(&job.job.binding.device);
                }
                Ok((json!({"id":id,"state":"cancelled","at":at}), Some(at)))
            })
            .await?;
        if let Some(at) = at {
            self.storage_delivery
                .record(json!({"event":"cancelled","id":reply["id"],"at":at}));
        }
        Ok(reply)
    }

    pub(super) async fn claim_storage(&self, id: DeviceId, body: Value) -> Result<Value> {
        let authority = self.identity.clone();
        let service = self.storage_delivery.clone();
        let clock = self.clock.clone();
        let pinned = service.pin()?;
        let (reply, grant) = self.write(move |tx| {
            let now = clock();
            let device = Device::get(tx, &id, false)?;
            let session = session(tx, &id, &device, body["session_id"].as_str(), now)?;
            expire(tx, now)?;
            let acknowledged: Option<AssignmentId> = field(body["acknowledged"].clone())?;
            let rearm = body["rearm"] == true;
            let memory_budget: Option<u64> = field(body["payload_buffer_limit_bytes"].clone())?;
            let mut candidates = tx.prepare("SELECT id FROM kvalah_storage_jobs_v1
                WHERE device_id=? AND (state='active' OR (state='pending' AND (generation=0 OR ?))
                OR id=(
                    SELECT id FROM kvalah_storage_jobs_v1 WHERE device_id=? AND state='completed'
                    ORDER BY rowid DESC LIMIT 1))
                ORDER BY CASE WHEN state='active' THEN 0 WHEN state='pending' AND generation>0 THEN 1
                    WHEN state='pending' THEN 2 ELSE 3 END, rowid DESC")
                .map_err(sql_error)?;
            let mut rows=candidates.query(params![id.as_str(),rearm,id.as_str()]).map_err(sql_error)?;
            let ceiling=service.part_ceiling();
            let mut blocked=None;
            let mut selected=None;
            while let Some(row)=rows.next().map_err(sql_error)? {
                let job: String=row.get(0).map_err(sql_error)?;
                let state=load(tx,&job.parse()?)?;
                state.owner(&id,&device,pinned)?;
                if acknowledged.as_ref() == Some(&state.job.binding.id) && state.status=="completed" {
                    continue;
                }
                let part_valid_ms = state.grant_ms.min(state.lease_ms).min(state.job.deadline.saturating_sub(now));
                let part = state.job.layout.chunk_bytes.min(state.job.layout.bytes);
                let reason = if enforce_part_ceiling(part, part_window_ms(part_valid_ms),ceiling).is_err() {
                    Some("STORAGE_PART_WINDOW")
                } else if memory_budget.is_some_and(|available| available < part_buffer_bytes(part)) {
                    Some("STORAGE_PAYLOAD_MEMORY")
                } else {
                    None
                };
                if state.status=="completed" || reason.is_none() {
                    selected=Some(state);
                    break;
                }
                blocked.get_or_insert((state.job.deadline,reason));
                // A live grant can still own an in-flight read. Keep its
                // exclusive active slot until completion, cancel or expiry.
                if state.status=="active" {
                    break;
                }
            }
            drop(rows);
            drop(candidates);
            let Some(mut state) = selected else {
                return Ok((match blocked {
                    Some((deadline,reason))=>json!({"task":null,"admission":{"reason":reason,
                        "deadline":deadline,"part_ceiling_bytes_s":ceiling}}),
                    None=>json!({"task":null}),
                },None));
            };
            if state.status == "completed" {
                return Ok((json!({"task":sign(&authority,JOB_KIND,&state.job)?,"receipt":state.receipt()}), None));
            }
            let remaining = signed_budget(tx, &id, &device, now)?;
            if remaining.is_none() || remaining == Some(0) {
                return Ok((json!({"task":null,"admission":{"reason":if remaining.is_none(){"STALE"}else{"TRAFFIC_CAP"},
                    "deadline":state.job.deadline,"full_payload_bytes":state.job.layout.bytes,"remaining_bytes":remaining}}), None));
            }
            let rearmed = state.status == "pending" && state.generation > 0;
            if state.session.as_ref() != Some(&session) {
                service.close_device(&id);
            }
            let grant = issue(tx, &mut state, session, now)?;
            state.job.validate()?;
            Ok((json!({"task":sign(&authority, JOB_KIND, &state.job)?,
                "grant":sign(&authority,GRANT_KIND,&grant)?,"part_ceiling_bytes_s":ceiling,
                "rearmed":rearmed}),Some(grant)))
        }).await?;
        if let Some(grant) = grant {
            if reply["rearmed"] == true {
                self.storage_delivery
                    .record(json!({"event":"rearmed","id":grant.binding.id,
                    "at":grant.issued,"generation":grant.generation,"sequence":grant.sequence}));
            }
            grant_event(&self.storage_delivery, &grant);
        }
        Ok(reply)
    }

    pub(super) async fn renew_storage(
        &self,
        device_id: DeviceId,
        id: AssignmentId,
        body: Value,
    ) -> Result<Value> {
        let authority = self.identity.clone();
        let peer = self.storage_delivery.pin()?;
        let ceiling = self.storage_delivery.part_ceiling();
        let clock = self.clock.clone();
        let (reply, grant) = self
            .write(move |tx| {
                let now = clock();
                let device = Device::get(tx, &device_id, false)?;
                let session = session(tx, &device_id, &device, body["session_id"].as_str(), now)?;
                let mut state = load(tx, &id)?;
                state.owner(&device_id, &device, peer)?;
                state.execution_live(now)?;
                if state.session.as_ref() != Some(&session)
                    || body["generation"] != state.generation
                {
                    return Err(err(
                        ErrorCode::SessionSuperseded,
                        "Storage session must reclaim the assignment",
                    ));
                }
                let grant = issue(tx, &mut state, session, now)?;
                Ok((json!({"grant":sign(&authority,GRANT_KIND,&grant)?,"part_ceiling_bytes_s":ceiling}), grant))
            })
            .await?;
        grant_event(&self.storage_delivery, &grant);
        Ok(reply)
    }

    pub(super) async fn finish_storage(
        &self,
        device_id: DeviceId,
        id: AssignmentId,
        body: Value,
    ) -> Result<Value> {
        let peer = self.storage_delivery.pin()?;
        let clock = self.clock.clone();
        let service = self.storage_delivery.clone();
        let (reply, recorded) = self
            .write(move |tx| {
                let now = clock();
                let mut state = load(tx, &id)?;
                let device = Device::get(tx, &device_id, false)?;
                let session = session(tx, &device_id, &device, body["session_id"].as_str(), now)?;
                state.owner(&device_id, &device, peer)?;
                if body["artifact"] != json!(state.job.binding.artifact)
                    || body["layout"] != json!(state.job.binding.layout)
                    || body["bytes"] != state.job.layout.bytes
                {
                    return Err(err(
                        ErrorCode::HashMismatch,
                        "Storage completion differs from the assignment",
                    ));
                }
                if state.status == "completed" {
                    if body["generation"] != state.generation {
                        return Err(err(
                            ErrorCode::SessionSuperseded,
                            "Storage completion generation changed",
                        ));
                    }
                    return Ok((state.receipt(), false));
                }
                state.execution_live(now)?;
                if state.session.as_ref() != Some(&session)
                    || body["generation"] != state.generation
                {
                    return Err(err(
                        ErrorCode::SessionSuperseded,
                        "Storage completion requires current owner",
                    ));
                }
                tx.execute(
                    "UPDATE kvalah_storage_jobs_v1 SET state='completed',finished_at=? WHERE id=?",
                    params![now, id.as_str()],
                )
                .map_err(sql_error)?;
                state.finished_at = Some(now);
                service.close_device(&device_id);
                Ok((state.receipt(), true))
            })
            .await?;
        if recorded {
            self.storage_delivery
                .record(json!({"event":"completed","id":reply["id"],
                "at":reply["finished_at"],"artifact":reply["artifact"],"bytes":reply["bytes"]}));
        }
        Ok(reply)
    }

    pub(super) async fn read_storage_part(
        &self,
        device: DeviceId,
        id: AssignmentId,
        index: usize,
        headers: &HeaderMap,
    ) -> Result<Response<Bytes>> {
        let request_id = headers
            .get("x-kc-request-id")
            .and_then(|v| v.to_str().ok())
            .and_then(|value| value.parse::<Sha256Digest>().ok());
        let mut fields = headers.get_all("x-kc-storage-grant").iter();
        let encoded = fields
            .next()
            .and_then(|v| v.to_str().ok())
            .filter(|v| v.len() <= 4096)
            .filter(|_| fields.next().is_none())
            .ok_or_else(|| err(ErrorCode::Unauthorized, "Storage grant required"))?;
        let raw = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| err(ErrorCode::BadSignature, "invalid Storage grant encoding"))?;
        let signer = PublicIdentity::from_spki_b64(&self.identity.public)?;
        let envelope = verify_envelope(&raw, &signer)?;
        let document: Value = serde_json::from_slice(envelope.canonical_payload())
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid Storage grant"))?;
        if envelope.kind() != &EnvelopeKind::Manifest || document["kind"] != GRANT_KIND {
            return Err(err(
                ErrorCode::ForbiddenScope,
                "invalid Storage grant scope",
            ));
        }
        let grant: Grant = field(document["payload"].clone())?;
        if grant.binding.id != id || grant.binding.device != device {
            return Err(err(
                ErrorCode::NotOwner,
                "Storage grant belongs to another assignment",
            ));
        }
        let peer = self.storage_delivery.pin()?;
        let service = self.storage_delivery.clone();
        let clock = self.clock.clone();
        let serial = grant.sequence;
        let generation = grant.generation;
        let job = id.clone();
        let authorized = self
            .read(move |tx| {
                let now = clock();
                let d = Device::get(tx, &device, false)?;
                let state = load(tx, &job)?;
                state.owner(&device, &d, peer)?;
                state.execution_live(now)?;
                session(tx, &device, &d, Some(grant.session.as_str()), now)?;
                grant.validate(now, state.job.deadline)?;
                if state.job.binding != grant.binding
                    || state.session.as_ref() != Some(&grant.session)
                    || grant.generation != state.generation
                    || grant.sequence > state.sequence
                    || grant.lease_expires > state.lease_expires
                {
                    return Err(err(
                        ErrorCode::ForbiddenScope,
                        "Storage grant is outside current authority",
                    ));
                }
                if index >= state.job.layout.parts.len() {
                    return Err(err(
                        ErrorCode::ForbiddenScope,
                        "Storage part is outside the signed layout",
                    ));
                }
                enforce_part_ceiling(
                    state.job.layout.parts[index].bytes,
                    part_window_ms(grant.expires - now),
                    service.part_ceiling(),
                )?;
                Ok((state.job.layout, service.permit(&grant, now)))
            })
            .await;
        let (layout, permit) = match authorized {
            Ok(permit) => permit,
            Err(error) => {
                self.storage_delivery
                    .record(json!({"event":"part_rejected","id":id,"index":index,
                    "generation":generation,"sequence":serial,"request_id":request_id,
                    "at":self.now(),"code":error.code}));
                return Err(error);
            }
        };
        self.storage_delivery
            .record(json!({"event":"part_requested","id":id,"index":index,
            "generation":generation,"sequence":serial,"request_id":request_id,"at":self.now()}));
        let cas = self.cas.clone();
        let part = tokio::task::spawn_blocking(move || cas.read_part(&layout, index))
            .await
            .map_err(|_| err(ErrorCode::Unavailable, "Storage part reader stopped"))??;
        let mut reply = Response::builder()
            .status(200)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, part.len())
            .header(header::CACHE_CONTROL, "no-store")
            .body(Bytes::from(part))
            .expect("fixed Storage response");
        reply.extensions_mut().insert(permit);
        Ok(reply)
    }
}

#[cfg(test)]
mod journal_tests {
    use super::*;

    #[test]
    fn the_4096_part_layout_fits_a_signed_control_reply() {
        use base64::engine::general_purpose::STANDARD;
        use ed25519_dalek::{SigningKey, pkcs8::EncodePrivateKey};

        let part = Artifact {
            sha256: sha256(b"metadata fixture part"),
            bytes: 512 << 10,
        };
        let layout = StreamLayout {
            sha256: sha256(b"metadata fixture artifact"),
            bytes: MAX_BYTES,
            chunk_bytes: part.bytes,
            parts: vec![part; 4096],
        };
        let key = SigningKey::from_bytes(&[23; 32]).to_pkcs8_der().unwrap();
        let identity =
            LabIdentity::from_pkcs8("proj-000000000001".into(), &STANDARD.encode(key.as_bytes()))
                .unwrap();
        let job = Job {
            binding: Binding {
                id: uuid().unwrap().parse().unwrap(),
                device: format!("dev-{}", "11".repeat(16)).parse().unwrap(),
                device_key: sha256(b"fixture key"),
                project: identity.project.clone(),
                peer: sha256(b"fixture peer"),
                artifact: layout.sha256,
                layout: layout.digest().unwrap(),
            },
            first_lease_expires: 120_000,
            deadline: 3_600_000,
            layout,
        };
        job.validate().unwrap();
        let envelope = serde_json::to_vec(&sign(&identity, JOB_KIND, &job).unwrap()).unwrap();
        assert!(envelope.len() < 512 << 10);
        let key = PublicIdentity::from_spki_b64(&identity.public).unwrap();
        assert_eq!(
            verify_envelope(&envelope, &key).unwrap().kind(),
            &EnvelopeKind::Manifest
        );
    }

    #[test]
    fn storage_observation_pages_detect_wrap_and_stale_process_cursors() {
        let mut journal = EventJournal::new("first".into());
        for _ in 0..EVENT_WINDOW + 3 {
            journal.push(json!({"event":"accepted_part"}));
        }
        assert_eq!(journal.page(None, 0, 10)["gap"], true);
        assert_eq!(
            journal.page(Some("first"), journal.cursor + 1, 10)["gap"],
            true
        );
        let page = journal.page(Some("first"), 3, usize::MAX);
        assert_eq!(page["gap"], false);
        assert_eq!(page["events"].as_array().unwrap().len(), EVENT_PAGE_LIMIT);
        assert_eq!(page["events"][0]["journal_seq"], 4);
        assert_eq!(
            journal.page(Some("first"), journal.cursor, 1)["events"],
            json!([])
        );
    }

    #[test]
    fn storage_observation_epoch_rejects_a_cursor_inside_a_restarted_window() {
        let mut journal = EventJournal::new("after-restart".into());
        for _ in 0..10 {
            journal.push(json!({"event":"part_requested"}));
        }
        for epoch in [None, Some("before-restart")] {
            let page = journal.page(epoch, 5, 100);
            assert_eq!(page["gap"], true);
            assert_eq!(page["events"], json!([]));
        }
        let first = journal.page(None, 0, 100);
        assert_eq!(first["epoch"], "after-restart");
        assert_eq!(first["events"].as_array().unwrap().len(), 10);
        assert_eq!(first["events"][0]["journal_seq"], 1);
    }
}
