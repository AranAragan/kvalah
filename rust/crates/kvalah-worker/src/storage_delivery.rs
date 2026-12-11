//! Receive Coordinator-owned Storage assignments under the enrolled session.
use super::*;
use crate::{artifact::wire_error, execution::TrainingDemand};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use kvalah_core::{AssignmentId, Sha256Digest, Timestamp};
use kvalah_governor::ResourcePermit;
use kvalah_protocol::{dto::Backend, hash::sha256};
use kvalah_security::{EnvelopeKind, verify_envelope};
use kvalah_storage::{
    Artifact, StreamEvent,
    delivery::{
        BASE, GRANT_KIND, Grant, JOB_KIND, Job, MAX_BYTES, enforce_part_ceiling, part_buffer_bytes,
        part_time_ms,
    },
};
use kvalah_transport::PART_READ_LIMIT;
use serde::de::DeserializeOwned;
use std::time::Duration;

const SLOT: &str = "storage-delivery";
const EVENT_LIMIT: usize = 1024;
const DAY_MS: u64 = 86_400_000;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct StorageAdmission {
    pub reason: StorageAdmissionReason,
    pub deadline: u64,
    pub part_ceiling_bytes_s: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StorageAdmissionReason {
    StoragePartWindow,
    StoragePayloadMemory,
    TrafficCap,
    Stale,
}

#[derive(Default)]
struct MemoryReentry {
    paused: Option<(u64, Option<Instant>)>,
}

impl MemoryReentry {
    fn hold(&mut self, required: u64) {
        let required = required.max(self.paused.map_or(0, |(bytes, _)| bytes));
        if required > 0 {
            self.paused = Some((required, None));
        }
    }

    fn observe_drop(&mut self, available: u64) {
        if let Some((required, above_since)) = self.paused.as_mut()
            && available < *required
        {
            *above_since = None;
        }
    }

    fn limit(&mut self, available: u64, now: Instant) -> u64 {
        if let Some((required, above_since)) = self.paused.as_mut() {
            if available < *required {
                *above_since = None;
            } else if now.duration_since(*above_since.get_or_insert(now)) < Duration::from_secs(2) {
                return required.saturating_sub(1);
            } else {
                self.paused = None;
            }
        }
        available
    }
}

#[derive(Clone, Debug, Serialize)]
struct Budget {
    required_bytes: u64,
    remaining_bytes: u64,
    deadline: u64,
    reset_at: Option<u64>,
    reason: Option<&'static str>,
}

fn budget(required: u64, remaining: u64, daily: u64, now: u64, deadline: u64) -> Budget {
    let next_day = (now / DAY_MS + 1) * DAY_MS;
    let reset_at = (next_day < deadline).then_some(next_day);
    let blocked = required > remaining
        && (remaining == 0 || reset_at.is_none() || required > remaining.saturating_add(daily));
    Budget {
        required_bytes: required,
        remaining_bytes: remaining,
        deadline,
        reset_at,
        reason: blocked.then_some("TRAFFIC_CAP"),
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn a_paused_large_part_needs_stable_memory_and_does_not_block_small_parts() {
        let mut gate = MemoryReentry::default();
        let now = Instant::now();
        let large = part_buffer_bytes(512 << 10);
        let small = part_buffer_bytes(16 << 10);
        gate.hold(large);
        assert_eq!(gate.limit(small, now), small);
        assert_eq!(gate.limit(large, now), large - 1);
        assert_eq!(gate.limit(large, now + Duration::from_secs(1)), large - 1);
        assert_eq!(gate.limit(small, now + Duration::from_millis(1500)), small);
        assert_eq!(gate.limit(large, now + Duration::from_secs(2)), large - 1);
        assert_eq!(gate.limit(large, now + Duration::from_secs(4)), large);
    }

    #[test]
    fn a_transfer_can_use_both_daily_budgets_only_inside_its_existing_deadline() {
        let before_rollover = DAY_MS - 9000;
        assert_eq!(
            budget(12, 5, 10, before_rollover, DAY_MS - 1).reason,
            Some("TRAFFIC_CAP")
        );
        assert_eq!(
            budget(12, 5, 10, before_rollover, DAY_MS + 25_000).reason,
            None
        );
        assert_eq!(
            budget(7, 0, 10, before_rollover, DAY_MS + 25_000).reset_at,
            Some(DAY_MS)
        );
        assert_eq!(
            budget(7, 0, 10, before_rollover, DAY_MS + 25_000).reason,
            Some("TRAFFIC_CAP")
        );
        assert_eq!(budget(7, 10, 10, DAY_MS + 1, DAY_MS + 25_000).reason, None);
        assert_eq!(budget(0, 0, 0, before_rollover, DAY_MS - 1).reason, None);
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub id: AssignmentId,
    pub artifact: Sha256Digest,
    pub layout: Sha256Digest,
    pub bytes: u64,
    pub chunk_bytes: u64,
    pub first_lease_expires: u64,
    pub started_at: u64,
    pub confirmed_at: Option<u64>,
    pub measured_wall_ms: Option<u64>,
    #[serde(skip)]
    monotonic_start: Instant,
    pub phase: &'static str,
    pub error: Option<String>,
    budget: Option<Budget>,
    pub generation: u64,
    pub grant_sequence: u64,
    pub requests: u64,
    pub received_bytes: u64,
    pub durable_bytes: u64,
    pub durable: Vec<usize>,
    pub reused: Vec<usize>,
    pub events: VecDeque<Value>,
    pub event_sequence: u64,
    #[cfg(feature = "fault-injection")]
    pub expired_grant_result: Option<String>,
}

impl Report {
    fn new(job: &Job) -> Self {
        Self {
            id: job.binding.id.clone(),
            artifact: job.binding.artifact,
            layout: job.binding.layout,
            bytes: job.layout.bytes,
            chunk_bytes: job.layout.chunk_bytes,
            first_lease_expires: job.first_lease_expires,
            started_at: wall_ms(),
            confirmed_at: None,
            measured_wall_ms: None,
            monotonic_start: Instant::now(),
            phase: "downloading",
            error: None,
            budget: None,
            generation: 0,
            grant_sequence: 0,
            requests: 0,
            received_bytes: 0,
            durable_bytes: 0,
            durable: Vec::with_capacity(job.layout.parts.len()),
            reused: Vec::new(),
            events: VecDeque::new(),
            event_sequence: 0,
            #[cfg(feature = "fault-injection")]
            expired_grant_result: None,
        }
    }

    fn event(&mut self, mut event: Value) {
        if self.events.len() == EVENT_LIMIT {
            self.events.pop_front();
        }
        event["at"] = json!(wall_ms());
        event["elapsed_ms"] = json!(self.monotonic_start.elapsed().as_millis() as u64);
        self.event_sequence += 1;
        event["serial"] = json!(self.event_sequence);
        self.events.push_back(event);
    }
}

#[derive(Clone, Default)]
pub(super) struct Observation {
    last: Arc<Mutex<Option<Report>>>,
    acknowledged: Arc<Mutex<Option<AssignmentId>>>,
    pending: Arc<Mutex<Option<StorageAdmission>>>,
    memory: Arc<Mutex<MemoryReentry>>,
}

impl Observation {
    pub(super) fn pending_admission(&self, now: u64) -> Option<StorageAdmission> {
        self.pending
            .lock()
            .unwrap()
            .filter(|outcome| outcome.deadline > now)
    }

    pub(super) fn report(&self) -> Option<Report> {
        self.last.lock().unwrap().clone()
    }

    pub(super) fn heartbeat(&self) -> Option<Value> {
        let locked = self.last.lock().unwrap();
        let report = locked.as_ref()?;
        Some(
            json!({"id":report.id,"phase":report.phase,"generation":report.generation,
            "received_bytes":report.received_bytes,"durable_bytes":report.durable_bytes,
            "budget":report.budget,"error":report.error}),
        )
    }

    fn update(&self, update: impl FnOnce(&mut Report)) {
        if let Some(report) = self.last.lock().unwrap().as_mut() {
            update(report);
        }
    }

    fn durable(&self, event: StreamEvent) {
        self.update(|report| {
            let (index, bytes, state) = match event {
                StreamEvent::Reused { index, bytes } => {
                    report.reused.push(index);
                    (index, bytes, "reused")
                }
                StreamEvent::Durable { index, bytes } => (index, bytes, "durable"),
                StreamEvent::DiskAdmission {
                    additional_bytes,
                    available_bytes,
                    headroom_bytes,
                } => {
                    report.event(
                        json!({"event":"disk_admission","additional_bytes":additional_bytes,
                        "available_bytes":available_bytes,"headroom_bytes":headroom_bytes}),
                    );
                    return;
                }
            };
            report.durable.push(index);
            report.durable_bytes += bytes;
            if state == "durable"
                && let Some(budget) = report.budget.as_mut()
            {
                budget.required_bytes = budget.required_bytes.saturating_sub(bytes);
            }
            report.event(json!({"event":state,"index":index,"bytes":bytes}));
        });
    }

    fn grant(&self, grant: &Grant) {
        self.update(|report| {
            report.grant_sequence = grant.sequence;
            report.generation = grant.generation;
            report.event(
                json!({"event":"grant","sequence":grant.sequence,"generation":grant.generation,
                "expires":grant.expires,"lease_expires":grant.lease_expires}),
            );
        });
    }
}

struct VerifiedGrant {
    grant: Grant,
    header: String,
    until: Instant,
    lease_until: Instant,
    part_ceiling_bytes_s: Option<u64>,
}

impl VerifiedGrant {
    fn verify(
        worker: &Worker,
        reply: &Value,
        authority: &kvalah_security::PublicIdentity,
        job: &Job,
        session: &SessionId,
    ) -> Result<Self> {
        let signed = &reply["grant"];
        let grant: Grant = manifest(signed, authority, GRANT_KIND)?;
        let server_now = worker.remote.now();
        if grant.binding != job.binding
            || &grant.session != session
            || grant.issued > server_now.saturating_add(5_000)
        {
            return Err(failure(
                ErrorCode::ForbiddenScope,
                "Storage grant belongs to another session",
            ));
        }
        let now = server_now.max(grant.issued);
        grant.validate(now, job.deadline)?;
        let start = Instant::now();
        let header = URL_SAFE_NO_PAD.encode(encoded(signed)?);
        let until = start + Duration::from_millis(grant.expires - now);
        let lease_until = start + Duration::from_millis(grant.lease_expires - now);
        Ok(Self {
            grant,
            header,
            until,
            lease_until,
            // This is a scheduling hint from the pinned TLS session. It
            // cannot extend any signed permission or lifetime.
            part_ceiling_bytes_s: reply["part_ceiling_bytes_s"]
                .as_u64()
                .filter(|rate| (1..=1_250_000_000).contains(rate)),
        })
    }

    fn remaining(&self) -> Result<Duration> {
        self.lease_until
            .checked_duration_since(Instant::now())
            .filter(|v| !v.is_zero())
            .ok_or_else(|| failure(ErrorCode::LeaseExpired, "Storage assignment expired"))
    }
}

struct Transfer<'a> {
    job: &'a Job,
    authority: &'a kvalah_security::PublicIdentity,
    session: &'a SessionId,
    latest: Mutex<Arc<VerifiedGrant>>,
    until: Instant,
    cancel: CancellationToken,
}

impl Transfer<'_> {
    fn current(&self) -> Arc<VerifiedGrant> {
        self.latest.lock().unwrap().clone()
    }

    fn target(&self, action: &str) -> String {
        format!("{BASE}/{}/{action}", self.job.binding.id)
    }
}

fn encoded(value: &Value) -> Result<Vec<u8>> {
    serde_json::to_vec(value)
        .map_err(|_| failure(ErrorCode::InvalidSchema, "invalid Storage envelope"))
}

fn manifest<T: DeserializeOwned>(
    signed: &Value,
    authority: &kvalah_security::PublicIdentity,
    kind: &str,
) -> Result<T> {
    let sealed = verify_envelope(&encoded(signed)?, authority)?;
    let value: Value = serde_json::from_slice(sealed.canonical_payload())
        .map_err(|_| failure(ErrorCode::InvalidSchema, "invalid signed Storage document"))?;
    if sealed.kind() != &EnvelopeKind::Manifest || value["kind"] != kind {
        return Err(failure(
            ErrorCode::ForbiddenScope,
            "incorrect Storage document scope",
        ));
    }
    serde_json::from_value(value["payload"].clone())
        .map_err(|_| failure(ErrorCode::InvalidSchema, "invalid signed Storage payload"))
}

fn matches_receipt(receipt: &Value, job: &Job) -> bool {
    receipt["state"] == "completed"
        && receipt["id"] == job.binding.id.as_str()
        && receipt["artifact"] == json!(job.binding.artifact)
        && receipt["layout"] == json!(job.binding.layout)
        && receipt["bytes"] == job.layout.bytes
}

impl Worker {
    pub(super) fn observe_storage_memory(&self, available: u64) {
        self.storage_delivery
            .memory
            .lock()
            .unwrap()
            .observe_drop(available);
    }

    fn allow_storage(&self, bytes: u64, buffer_bytes: u64, stage: &'static str) -> Result<()> {
        self.allow_storage_reentry(bytes, buffer_bytes, buffer_bytes, stage)
    }

    fn allow_storage_reentry(
        &self,
        bytes: u64,
        additional_ram: u64,
        reentry_ram: u64,
        stage: &'static str,
    ) -> Result<()> {
        self.check_transfer(bytes, additional_ram, true, |detail| {
            if matches!(
                detail["reason"].as_str(),
                Some("low_memory" | "sensor_unavailable_memory")
            ) {
                self.storage_delivery
                    .memory
                    .lock()
                    .unwrap()
                    .hold(reentry_ram);
            }
            self.storage_delivery.update(|report| {
                report.event(json!({
                    "event":"governor_denied","role":"model_transfer","stage":stage,
                    "reentry_buffer_bytes":reentry_ram,"governor":detail,
                }))
            });
        })
    }

    /// Cumulative bytes are sampled on the same clock as the signed probe.
    /// A caller can exclude samples that straddle an assignment boundary.
    pub fn storage_read_progress(&self) -> (Option<AssignmentId>, bool, u64) {
        let active = self.storage_delivery.last.lock().unwrap();
        let id = active
            .as_ref()
            .filter(|report| report.phase == "downloading")
            .map(|report| report.id.clone());
        let (in_flight, bytes) = self.remote.receive_body_progress();
        (id, in_flight, bytes)
    }

    /// Signed Control-lane round trip for an already enrolled Worker.
    pub async fn storage_control_rtt(&self) -> Result<f64> {
        self.session()?;
        let start = Instant::now();
        let state = self.remote.get("/v2/devices/state", &self.stop).await?;
        if state["state"] != "active" {
            return Err(failure(
                ErrorCode::NotOwner,
                "Worker is not enrolled and active",
            ));
        }
        Ok(start.elapsed().as_secs_f64() * 1000.0)
    }

    #[cfg(feature = "fault-injection")]
    pub fn enable_storage_expiry_probe(&self) {
        self.prove_storage_expiry.store(true, Ordering::Release);
    }

    pub(super) async fn work_storage(&self) -> Result<Option<u64>> {
        if self.storage_stop.is_cancelled() {
            return Ok(None);
        }
        self.allow_storage(0, 0, "claim")?;
        let session = self.session()?;
        let acknowledged = self.storage_delivery.acknowledged.lock().unwrap().clone();
        let available = self
            .state
            .lock()
            .unwrap()
            .governor
            .transfer_buffer_limit(self.moment());
        let buffer = self
            .storage_delivery
            .memory
            .lock()
            .unwrap()
            .limit(available, Instant::now());
        let reply = self
            .remote
            .post(
                &format!("{BASE}/claim"),
                json!({"session_id":session,"acknowledged":acknowledged,"rearm":true,
                    "payload_buffer_limit_bytes":buffer}),
                &self.storage_stop,
            )
            .await?;
        if reply["task"].is_null() {
            *self.storage_delivery.pending.lock().unwrap() =
                serde_json::from_value(reply["admission"].clone()).ok();
            return Ok(None);
        }
        *self.storage_delivery.pending.lock().unwrap() = None;
        let authority = kvalah_security::PublicIdentity::from_spki_b64(&self.link.coordinator_key)?;
        let job: Job = manifest(&reply["task"], &authority, JOB_KIND)?;
        job.validate()?;
        let peer: Sha256Digest = self
            .link
            .pin
            .replace(':', "")
            .to_ascii_lowercase()
            .parse()?;
        if job.binding.device != *self.device()
            || job.binding.device_key != self.link.key_digest
            || job.binding.project != self.link.project
            || job.binding.peer != peer
        {
            return Err(failure(
                ErrorCode::ForbiddenScope,
                "Storage assignment is outside this enrollment",
            ));
        }
        if matches_receipt(&reply["receipt"], &job) {
            let store = self.store.artifact_staging(SLOT, MAX_BYTES)?;
            let layout = job.layout.clone();
            tokio::task::spawn_blocking(move || store.contents(&layout))
                .await
                .map_err(|_| {
                    failure(ErrorCode::Unavailable, "Storage completion reader stopped")
                })??;
            let mut report = Report::new(&job);
            report.phase = "committed";
            report.confirmed_at = reply["receipt"]["finished_at"].as_u64();
            report.generation = reply["receipt"]["generation"].as_u64().unwrap_or_default();
            report.grant_sequence = reply["receipt"]["sequence"].as_u64().unwrap_or_default();
            report.durable_bytes = job.layout.bytes;
            report.durable.extend(0..job.layout.parts.len());
            report.event(json!({"event":"completion_replayed"}));
            *self.storage_delivery.last.lock().unwrap() = Some(report);
            *self.storage_delivery.acknowledged.lock().unwrap() = Some(job.binding.id.clone());
            return Ok(Some(500));
        }
        let grant = Arc::new(VerifiedGrant::verify(
            self, &reply, &authority, &job, &session,
        )?);
        *self.storage_delivery.last.lock().unwrap() = Some(Report::new(&job));
        self.storage_delivery.grant(&grant.grant);
        if reply["rearmed"] == true {
            self.storage_delivery.update(|report| {
                report.event(json!({
                    "event":"rearmed","generation":grant.grant.generation,
                    "lease_expires":grant.grant.lease_expires
                }))
            });
        }
        let buffer = part_buffer_bytes(job.layout.chunk_bytes.min(job.layout.bytes));
        if let Err(error) = self.allow_storage(0, buffer, "before_permit") {
            self.persist_storage_pause(&job, &grant, error.code())
                .await?;
            self.storage_delivery.update(|report| {
                report.phase = "interrupted";
                report.error = Some(error.code().into());
            });
            return Err(error);
        }
        let permit = self.signed_storage_permit(TrainingDemand {
            job: job.binding.id.as_str(),
            backend: Backend::Mock,
            model: None,
            context: 0,
            ram: buffer,
            // The staging owner checks fresh volume space after verifying
            // the durable ledger, while holding its cross-process lock.
            disk: 0,
            traffic: 0,
            remaining_ms: grant.remaining()?.as_millis() as u64,
        });
        let permit = match permit {
            Ok(permit) => permit,
            Err(error) => {
                self.storage_delivery.update(|report| {
                    report.phase = "interrupted";
                    report.error = Some(error.code().into());
                    report.event(json!({"event":"admission_refused","role":"model_transfer",
                        "code":error.code(),"permit":"not_acquired"}));
                });
                self.persist_storage_pause(&job, &grant, error.code())
                    .await?;
                return Err(error);
            }
        };
        self.phase("STORAGE_DOWNLOADING", Some(job.binding.id.to_string()));
        let transfer = Transfer {
            job: &job,
            authority: &authority,
            session: &session,
            latest: Mutex::new(grant.clone()),
            until: Instant::now()
                + Duration::from_millis(job.deadline.saturating_sub(self.remote.now())),
            cancel: self.storage_stop.child_token(),
        };
        let result = self.receive_storage(&transfer, &permit, grant).await;
        self.state
            .lock()
            .unwrap()
            .governor
            .release_quiesced(&permit);
        self.storage_delivery.update(|report| match &result {
            Ok(confirmed_at) => {
                report.phase = "committed";
                report.confirmed_at = *confirmed_at;
                report.measured_wall_ms = Some(report.monotonic_start.elapsed().as_millis() as u64);
                report.event(json!({"event":"committed"}));
            }
            Err(error) => {
                report.phase = match error.code() {
                    "STOPPED" => "cancelled",
                    "TRAFFIC_CAP"
                        if report.budget.as_ref().is_some_and(|b| b.reset_at.is_some()) =>
                    {
                        "waiting_budget"
                    }
                    "TRAFFIC_CAP" => "blocked_budget",
                    _ => "interrupted",
                };
                report.error = Some(error.code().into());
                report.event(
                    json!({"event":report.phase,"code":error.code(),"role":"model_transfer",
                        "storage_consent":self.storage_opt_in.load(Ordering::Acquire),
                        "worker_stopping":self.stop.is_cancelled(),"storage_stopping":self.storage_stop.is_cancelled()}),
                );
            }
        });
        self.phase("IDLE", None);
        if let Err(error) = &result {
            self.persist_storage_pause(&job, &transfer.current(), error.code())
                .await?;
        }
        match result {
            Ok(_) => *self.storage_delivery.acknowledged.lock().unwrap() = Some(job.binding.id),
            Err(ref error) if error.code() == "STOPPED" => (),
            Err(ref error) if error.code() == "TRAFFIC_CAP" => {
                // Release the local permit while waiting. The next claim
                // revalidates the session and has the same immutable deadline.
                let retry = (transfer
                    .current()
                    .remaining()
                    .map_or(0, |v| v.as_millis() as u64)
                    / 2)
                .clamp(500, 30_000);
                return Ok(Some(retry));
            }
            Err(error) => return Err(error),
        }
        Ok(Some(500))
    }

    async fn persist_storage_pause(
        &self,
        job: &Job,
        grant: &VerifiedGrant,
        reason: &str,
    ) -> Result<()> {
        let governor = self
            .storage_delivery
            .last
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|report| {
                report
                    .events
                    .iter()
                    .rev()
                    .find(|event| event["event"] == "governor_denied")
            })
            .map(|event| event["governor"].clone());
        let record = json!({"job":job.binding.id,"artifact":job.binding.artifact,
            "layout":job.binding.layout,"generation":grant.grant.generation,
            "lease_expires":grant.grant.lease_expires,"deadline":job.deadline,
            "reason":reason,"governor":governor,"at":wall_ms()});
        let bytes = serde_json::to_vec(&record).map_err(|_| invalid())?;
        let directory = self.store.storage_pause_directory()?;
        tokio::task::spawn_blocking(move || {
            directory.replace("storage-last-interruption.json", &bytes)
        })
        .await
        .map_err(|_| failure(ErrorCode::Unavailable, "Storage pause writer stopped"))??;
        Ok(())
    }

    async fn receive_storage(
        &self,
        transfer: &Transfer<'_>,
        permit: &ResourcePermit,
        initial: Arc<VerifiedGrant>,
    ) -> Result<Option<u64>> {
        let done = CancellationToken::new();
        let data = async {
            let received = async {
                self.stage_storage(transfer, &initial).await?;
                self.complete_storage(transfer).await
            }
            .await;
            done.cancel();
            received
        };
        let control = async {
            let result = self
                .keep_storage_live(transfer, permit, &done, &initial)
                .await;
            if result.is_err() {
                transfer.cancel.cancel();
            }
            result
        };
        let (completed, renewed) = tokio::join!(data, control);
        // A server-confirmed commit can race with a final renewal. An
        // ambiguous reply still goes through claim/replay on the next pass.
        if completed.is_err() {
            renewed?;
        }
        completed
    }

    async fn complete_storage(&self, transfer: &Transfer<'_>) -> Result<Option<u64>> {
        let grant = transfer.current();
        grant.remaining()?;
        self.allow_storage(0, 0, "complete")?;
        let binding = &transfer.job.binding;
        let finished = self.remote.post(&transfer.target("complete"),json!({
            "session_id":transfer.session,"generation":grant.grant.generation,"artifact":binding.artifact,
            "layout":binding.layout,"bytes":transfer.job.layout.bytes,
        }),&transfer.cancel).await?;
        if !matches_receipt(&finished, transfer.job) {
            return Err(failure(
                ErrorCode::HashMismatch,
                "unconfirmed Storage completion",
            ));
        }
        if self.inject_fault(FaultPoint::StorageCompleteAckLoss) {
            return Err(failure(
                ErrorCode::Unavailable,
                "Storage completion response dropped",
            ));
        }
        Ok(finished["finished_at"].as_u64())
    }

    async fn stage_storage(&self, transfer: &Transfer<'_>, _initial: &VerifiedGrant) -> Result<()> {
        let store = Arc::new(self.store.artifact_staging(SLOT, MAX_BYTES)?);
        let observation = self.storage_delivery.clone();
        #[cfg(feature = "fault-injection")]
        let probed = AtomicBool::new(false);
        let (_, file) = store
            .receive_async_observed(
                transfer.job.layout.clone(),
                |index, part| {
                    #[cfg(feature = "fault-injection")]
                    let probed = &probed;
                    async move {
                        #[cfg(feature = "fault-injection")]
                        self.probe_expired_storage_grant(transfer, _initial, probed)
                            .await;
                        self.storage_part(transfer, index, part).await
                    }
                },
                move |event| observation.durable(event),
                |required| {
                    if transfer.cancel.is_cancelled() {
                        return Err(failure(ErrorCode::Stopped, "Storage stopped"));
                    }
                    transfer.current().remaining()?;
                    self.storage_budget(required, transfer.job.deadline)?;
                    self.allow_storage(0, 0, "before_staging")
                },
            )
            .await?;
        drop(file);
        Ok(())
    }

    fn storage_budget(&self, required: u64, deadline: u64) -> Result<()> {
        let now = wall_ms();
        let daily = self.traffic_capacity(&self.state.lock().unwrap());
        let mut plan = budget(
            required,
            daily.saturating_sub(self.traffic_used()),
            daily,
            now,
            now.saturating_add(deadline.saturating_sub(self.remote.now())),
        );
        plan.deadline = deadline;
        self.storage_delivery.update(|report| {
            report.event(json!({"event":"traffic_admission","budget":plan}));
            report.budget = Some(plan.clone());
        });
        if plan.reason.is_some() {
            return Err(failure(
                ErrorCode::TrafficCap,
                "Storage payload exceeds the current transfer budget",
            ));
        }
        Ok(())
    }

    async fn storage_part(
        &self,
        transfer: &Transfer<'_>,
        index: usize,
        part: Artifact,
    ) -> Result<Vec<u8>> {
        let path = transfer.target(&format!("parts/{index}"));
        let remaining = transfer.until.saturating_duration_since(Instant::now());
        let read = self.remote.data.read_owned_attempt(part.bytes as usize, remaining, &transfer.cancel, |read,retry_deadline| {
            let path = &path;
            async move {
                self.data_attempt(&transfer.cancel, retry_deadline, async {
                let admission = Instant::now();
                let grant = transfer.current();
                let server_left=Duration::from_millis(grant.grant.expires.saturating_sub(self.remote.now()));
                let grant_cutoff=grant.until.min(admission+server_left);
                let retry_cutoff=retry_deadline.into_std();
                let cutoff=grant_cutoff.min(transfer.until).min(retry_cutoff);
                enforce_part_ceiling(part.bytes,
                    (grant.grant.expires-grant.grant.issued).min(PART_READ_LIMIT.as_millis() as u64),
                    grant.part_ceiling_bytes_s)
                    .map_err(|error|wire_error(error.into()))?;
                let goodput=self.remote.data.conservative_goodput();
                let estimated_rate=goodput.into_iter().chain(grant.part_ceiling_bytes_s).min();
                let overhead=self.remote.data.observation().rtt_p95_ms.unwrap_or(250);
                let body=estimated_rate.map_or(0,|rate| part_time_ms(part.bytes,rate,0));
                if body>=PART_READ_LIMIT.as_millis() as u64 {
                    return Err(TransportError::new(Diagnostic::Unknown,"CONFLICT").into());
                }
                let estimate=body.saturating_add(if estimated_rate.is_some(){overhead}else{0});
                let Some(before)=cutoff.checked_sub(Duration::from_millis(estimate)).filter(|at| *at>admission) else {
                    return Err(TransportError::new(Diagnostic::ResponseTimeout, "UNAVAILABLE").into());
                };
                let mut charge=self.store.storage_read_charge(part.bytes,before,&transfer.cancel)
                    .map_err(|error|wire_error(error.into()))?;
                let request_id=*charge.request_id();
                let mut trace=ReadAttempt {
                    observation:&self.storage_delivery, index, request_id, started:admission,
                    cutoff, cutoff_reason: if cutoff==transfer.until {"job_deadline"}
                        else if cutoff==retry_cutoff {"retry_budget"} else {"signed_grant"},
                    stop:&transfer.cancel, handed_to_http:false, recorded:false,
                };
                let result = async {
                let now=wall_ms();
                let at=Timestamp::try_from(now).map_err(|error|wire_error(error.into()))?;
                let limit=self.traffic_capacity(&self.state.lock().unwrap());
                let buffer=part_buffer_bytes(transfer.job.layout.chunk_bytes.min(transfer.job.layout.bytes));
                let reservation=match self.allow_storage(part.bytes,buffer,"before_reserve") {
                    Err(error)=>Err(error),
                    Ok(())=>charge.reserve(at,limit).await.map_err(Into::into),
                };
                if let Err(error)=reservation {
                    if error.code() == "TRAFFIC_CAP" {
                        let remaining_bytes = self.available_transfer();
                        self.storage_delivery.update(|report| {
                            if let Some(budget) = report.budget.as_mut() {
                                budget.remaining_bytes = remaining_bytes;
                                budget.reason = Some("TRAFFIC_CAP");
                            }
                        });
                    }
                    return Err(wire_error(error));
                }
                self.storage_delivery.update(|report| report.event(json!({
                    "event":"quota_reserved","index":index,"request_id":request_id,"bytes":part.bytes
                })));
                let used=charge.arm().await.map_err(|error|wire_error(error.into()))?;
                self.allow_storage(0,buffer,"before_http").map_err(wire_error)?;
                if !self.storage_opt_in.load(Ordering::Acquire)
                    || self.session().map_err(wire_error)?!=*transfer.session {
                    return Err(TransportError::new(Diagnostic::Cancelled, "STOPPED"));
                }
                if wall_ms()/DAY_MS!=now/DAY_MS {
                    return Err(TransportError::new(Diagnostic::ResponseTimeout, "UNAVAILABLE"));
                }
                if self.remote.now()>=grant.grant.expires || Instant::now()>=cutoff {
                    return Err(TransportError::new(Diagnostic::ResponseTimeout, "UNAVAILABLE"));
                }
                let request=self.remote.storage_part_request(path,&grant.header,Some(request_id))?;
                charge.begin_http().map_err(|error|wire_error(error.into()))?;
                trace.handed_to_http=true;
                self.record_transfer_usage(used,now);
                self.storage_delivery.update(|report| {
                    report.requests += 1;
                    report.event(json!({"event":"requested","index":index,"sequence":grant.grant.sequence,
                        "request_id":request_id,"cutoff_ms":grant.grant.expires,"quota_used_bytes":used,
                        "estimated_part_ms":estimate,"observed_goodput_bytes_s":goodput,
                        "configured_ceiling_bytes_s":grant.part_ceiling_bytes_s,
                        "dispatch_window_remaining_ms":cutoff.saturating_duration_since(Instant::now()).as_millis() as u64,
                        "dispatch_window_source":trace.cutoff_reason,
                        "admission_ms":admission.elapsed().as_secs_f64()*1000.0}));
                });
                let request = self.remote.read_signed_part(request,part.bytes as usize,read,&transfer.cancel);
                let (content, timing) = tokio::time::timeout_at(tokio::time::Instant::from_std(cutoff),request).await
                    .map_err(|_| TransportError::new(Diagnostic::ResponseTimeout,"UNAVAILABLE"))??;
                let hash = Instant::now();
                if sha256(&content) != part.sha256 {
                    return Err(TransportError::new(Diagnostic::Unknown,"HASH_MISMATCH"));
                }
                self.storage_delivery.update(|report| {
                    report.received_bytes += part.bytes;
                    let ms = |d: Duration| d.as_secs_f64()*1000.0;
                    report.event(json!({"event":"received","index":index,"request_id":request_id,"bytes":part.bytes,
                        "connect_ms":timing.connect.map(ms),"tls_ms":timing.tls.map(ms),"headers_ms":ms(timing.headers),
                        "body_ms":ms(timing.body),"sha256_ms":ms(hash.elapsed())}));
                });
                Ok(content)
                }.await;
                trace.finish(result.as_ref().err());
                Ok(result.map_err(|error| if error.code=="LEASE_EXPIRED" {
                    TransportError::new(Diagnostic::ResponseTimeout,"UNAVAILABLE")
                } else { error })?)
                }).await.map_err(wire_error)
            }
        });
        let content = read.await?;
        transfer.current().remaining()?;
        Ok(content)
    }

    async fn keep_storage_live(
        &self,
        transfer: &Transfer<'_>,
        permit: &ResourcePermit,
        done: &CancellationToken,
        initial: &VerifiedGrant,
    ) -> Result<()> {
        let interval = Duration::from_millis(
            ((initial.grant.expires - initial.grant.issued) / 4).clamp(200, 2000),
        );
        let reentry_ram = part_buffer_bytes(
            transfer
                .job
                .layout
                .chunk_bytes
                .min(transfer.job.layout.bytes),
        );
        loop {
            tokio::select! {
                biased;
                _ = done.cancelled() => return Ok(()),
                _ = transfer.cancel.cancelled() => return Err(failure(ErrorCode::Stopped,"Storage stopped")),
                _ = tokio::time::sleep(interval) => (),
            }
            let current = transfer.current();
            let remaining = current.remaining()?;
            if !self.storage_opt_in.load(Ordering::Acquire) {
                return Err(failure(ErrorCode::Paused, "Storage consent withdrawn"));
            }
            // The operating system's free-memory sample already reflects the
            // held buffer. Fence a future attempt without reserving it again.
            self.allow_storage_reentry(0, 0, reentry_ram, "renew_reservation")?;
            let at = self.moment();
            {
                let mut state = self.state.lock().unwrap();
                if !state.governor.renew_resources(
                    permit,
                    at,
                    at.monotonic_ms + (remaining.as_millis() as u64).min(120_000),
                ) {
                    drop(state);
                    self.storage_delivery.update(|report| report.event(json!({
                        "event":"governor_permit_lost","role":"model_transfer","stage":"renew_permit",
                        "generation":current.grant.generation,"grant_sequence":current.grant.sequence,
                        "remaining_ms":remaining.as_millis() as u64,
                    })));
                    return Err(failure(
                        ErrorCode::Paused,
                        "Storage buffer or permit no longer available",
                    ));
                }
            }
            let renew_target = transfer.target("renew");
            let sent_at = Instant::now();
            let renewed = tokio::select! {
                biased;
                _ = done.cancelled() => return Ok(()),
                reply = tokio::time::timeout(remaining,self.remote.post(&renew_target,
                    json!({"session_id":transfer.session,"generation":current.grant.generation}),&transfer.cancel)) => reply,
            };
            self.storage_delivery.update(|report| report.event(json!({
                "event":"control_renew",
                "grant_sequence":current.grant.sequence,
                "round_trip_ms":sent_at.elapsed().as_secs_f64()*1000.0,
                "remaining_ms":current.lease_until.saturating_duration_since(Instant::now()).as_millis() as u64,
                "code": match &renewed {
                    Ok(Ok(_))=>None,
                    Ok(Err(error))=>Some(error.code.as_str()),
                    Err(_)=>Some("LEASE_DEADLINE"),
                },
            })));
            let reply = match renewed {
                Ok(Ok(reply)) => reply,
                Ok(Err(error)) if error.code == "UNAVAILABLE" || error.code == "RATE_LIMITED" => {
                    continue;
                }
                Ok(Err(error)) => return Err(error.into()),
                Err(_) => return Err(failure(ErrorCode::LeaseExpired, "Storage renewal expired")),
            };
            let grant = Arc::new(VerifiedGrant::verify(
                self,
                &reply,
                transfer.authority,
                transfer.job,
                transfer.session,
            )?);
            if grant.grant.generation != current.grant.generation
                || grant.grant.sequence <= current.grant.sequence
                || grant.grant.lease_expires < current.grant.lease_expires
            {
                return Err(failure(
                    ErrorCode::ForbiddenScope,
                    "regressive Storage grant",
                ));
            }
            self.storage_delivery.grant(&grant.grant);
            *transfer.latest.lock().unwrap() = grant;
        }
    }

    #[cfg(feature = "fault-injection")]
    async fn probe_expired_storage_grant(
        &self,
        transfer: &Transfer<'_>,
        initial: &VerifiedGrant,
        probed: &AtomicBool,
    ) {
        if !self.prove_storage_expiry.load(Ordering::Acquire)
            || Instant::now() <= initial.until + Duration::from_millis(100)
            || probed.swap(true, Ordering::AcqRel)
        {
            return;
        }
        // Use the idle Data slot between parts so the refusal comes from the Coordinator.
        let first = &transfer.job.layout.parts[0];
        let result = async {
            let request = self.remote.storage_part_request(
                &transfer.target("parts/0"),
                &initial.header,
                None,
            )?;
            self.remote
                .read_signed_part(
                    request,
                    first.bytes as usize,
                    Duration::from_secs(2),
                    &transfer.cancel,
                )
                .await
        }
        .await;
        let code = result.map_or_else(|error| error.code, |_| "UNEXPECTED_SUCCESS".into());
        self.storage_delivery.update(|report| {
            report.expired_grant_result = Some(code.clone());
            report.event(json!({"event":"expired_grant_probe","code":code,"sequence":initial.grant.sequence}));
        });
    }
}

struct ReadAttempt<'a> {
    observation: &'a Observation,
    index: usize,
    request_id: Sha256Digest,
    started: Instant,
    cutoff: Instant,
    cutoff_reason: &'static str,
    stop: &'a CancellationToken,
    handed_to_http: bool,
    recorded: bool,
}

impl ReadAttempt<'_> {
    fn finish(&mut self, error: Option<&TransportError>) {
        use kvalah_transport::Phase;
        let reason = match error {
            None => "received",
            Some(error) if error.code == "LEASE_EXPIRED" && !self.handed_to_http => {
                self.cutoff_reason
            }
            Some(error) if error.code == "LEASE_EXPIRED" => "signed_grant",
            Some(error) if error.category == Diagnostic::Cancelled => "cancelled",
            Some(error) if error.category == Diagnostic::ResponseTimeout => match error.phase {
                Some(Phase::ReadProgress) => "body_progress",
                Some(Phase::Body) => "absolute_body",
                _ if Instant::now() >= self.cutoff => self.cutoff_reason,
                _ => "response_timeout",
            },
            Some(error) if error.code == "PAUSED" => "governor",
            Some(error) if error.code == "TRAFFIC_CAP" => "quota",
            Some(_) => "request_error",
        };
        self.recorded = true;
        self.record(reason, error);
    }

    fn record(&self, reason: &str, error: Option<&TransportError>) {
        self.observation.update(|report| {
            report.event(json!({
                "event":"request_terminal","index":self.index,"request_id":self.request_id,
                "outcome":reason,"code":error.map(|e| e.code.as_str()),
                "transport_phase":error.and_then(|e| e.phase).map(|p| format!("{p:?}")),
                "handed_to_http":self.handed_to_http,
                "attempt_ms":self.started.elapsed().as_millis() as u64,
                "remaining_ms":self.cutoff.saturating_duration_since(Instant::now()).as_millis() as u64,
            }));
        });
    }
}

impl Drop for ReadAttempt<'_> {
    fn drop(&mut self) {
        if !self.recorded {
            self.record(
                if self.stop.is_cancelled() {
                    "cancelled"
                } else if Instant::now() >= self.cutoff {
                    self.cutoff_reason
                } else {
                    "attempt_dropped"
                },
                None,
            );
        }
    }
}
