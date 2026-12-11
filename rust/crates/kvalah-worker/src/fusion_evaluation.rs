//! Signed Evaluation leases, scoped artifacts and durable receipt delivery.

mod native;
pub use native::EvaluationModel;
pub(crate) use native::NativeLane;

#[cfg(feature = "fault-injection")]
use crate::Phase;
use crate::{FaultPoint, Result, Worker, failure, wall_ms};
use kvalah_core::{AssignmentId, ErrorCode, SessionId, Sha256Digest, Timestamp};
#[cfg(feature = "fault-injection")]
use kvalah_fusion::evaluation::Split;
use kvalah_fusion::evaluation::{Assignment, verify_assignment};
#[cfg(feature = "fault-injection")]
use kvalah_governor::Sensors;
use kvalah_governor::{Demand, PermitRequest, ResourcePermit, Resources};
#[cfg(feature = "fault-injection")]
use kvalah_protocol::dto::EvaluationOperation;
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    dto::Backend,
    hash::sha256,
};
use kvalah_scheduler::{DeviceSnapshot, MemoryPressure, Requirement, Workload};
use kvalah_security::{EnvelopeKind, EvaluationScope, PublicIdentity, verify_envelope};
use kvalah_storage::{FileOutbox, OutboxEntry, StreamLayout};
use kvalah_transport::CancellationToken;
#[cfg(feature = "fault-injection")]
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{io::Read, sync::atomic::Ordering, time::Instant};

const BASE: &str = "/v2/fusion/evaluation";
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
#[cfg(feature = "fault-injection")]
const DATA_LIMIT: u64 = 16 * MIB;

#[cfg(feature = "fault-injection")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationFixture {
    model: Sha256Digest,
    dataset: Sha256Digest,
    source_repo: String,
    source_revision: String,
    runtime: Value,
}

#[cfg(feature = "fault-injection")]
pub(crate) struct FixtureLane {
    binding: EvaluationFixture,
    outbox: FileOutbox,
}

fn invalid() -> crate::WorkerError {
    failure(ErrorCode::InvalidSchema, "invalid evaluation message")
}

fn field<T: DeserializeOwned>(value: &Value) -> Result<T> {
    serde_json::from_value(value.clone()).map_err(|_| invalid())
}

fn canonical(value: &Value) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value).map_err(|_| invalid())?;
    Ok(canonical_json(&bytes, Limits::default())?)
}

fn status_path(id: &AssignmentId, suffix: &str, session: &SessionId) -> String {
    format!("{BASE}/{id}/{suffix}?session_id={session}")
}

fn evaluation_authority(link: &crate::Enrollment, signer: Sha256Digest) -> Result<Sha256Digest> {
    canonical(&json!({
        "format":"kvalah-evaluation-outbox-authority/1","project":link.project,
        "coordinator_key":link.coordinator_key,"pin":link.pin,
        "device":link.device,"worker_key":link.key_digest,"evaluation_signer":signer,
    }))
    .map(|bytes| sha256(&bytes))
}

fn verify_restart(
    status: &Value,
    saved: &Value,
    record: &Value,
    signer: &PublicIdentity,
    session: &SessionId,
) -> Result<()> {
    let proof = verify_envelope(&canonical(&status["retirement"])?, signer)?;
    let scope: Value = serde_json::from_slice(proof.canonical_payload()).map_err(|_| invalid())?;
    let valid_revision = scope["control_revision"].as_u64().is_some_and(|n| n > 0);
    let generation = field::<Timestamp>(&scope["assignment_generation"])?;
    let digest = field::<Sha256Digest>(&scope["assignment_sha256"])?;
    // Prior signed receipts identify their assignment generation by UUID.
    // A new journal additionally pins the original signed manifest and expiry.
    let binding = match saved.get("assignment_binding") {
        None => true,
        Some(binding) => {
            binding["sha256"] == json!(digest) && binding["generation"] == json!(generation)
        }
    };
    if proof.kind() != &EnvelopeKind::Manifest
        || scope["kind"] != "evaluation-retirement/v1"
        || scope["status"] != "RESTART_REQUIRED"
        || scope["device_id"] != record["device_id"]
        || scope["assignment_id"] != record["assignment_id"]
        || scope["evaluation_id"] != record["evaluation_id"]
        || scope["session_id"] != session.as_str()
        || !valid_revision
        || !binding
    {
        return Err(failure(
            ErrorCode::ForbiddenScope,
            "evaluation restart scope differs",
        ));
    }
    Ok(())
}

fn evaluation_artifact(kind: &Value) -> Result<(&'static str, &'static str)> {
    match kind.as_str() {
        Some("validation" | "test") => Ok(("evaluation-rows", "rows.json")),
        Some("manifest") => Ok(("evaluation-manifest", "manifest.json")),
        Some("checkpoint") => Ok(("evaluation-checkpoint", "base.safetensors")),
        _ => Err(invalid()),
    }
}

#[cfg(feature = "fault-injection")]
impl FixtureLane {
    pub fn heartbeat(&self, report: &mut Value, sensors: &Sensors, probed: bool) {
        let observed = &self.binding.runtime;
        report["capabilities"] = json!({"backend":"cuda","fusion_evaluation_v1":probed,"fusion_reliable_v1":true,
            "runtime": observed["runtime"],"runtime_check":{
                "evidence":observed,"app_version":observed["runtime"]["kvalah"],"checked_at":report["metrics"]["ram_sample_age_ms"].as_u64().map(|age|wall_ms().saturating_sub(age))},
            "preflight_ok":probed,"preflight_max_length":256,"laboratory_fixture":true,
            "variants":[{"profile_id":"ministral3b-ffa-r8-v1","variant_id":"cuda-nf4","files_digest":self.binding.model}]});
        let available = sensors
            .vram_total_bytes
            .zip(sensors.vram_used_bytes)
            .map(|(total, used)| total.saturating_sub(used));
        report["metrics"]["fusion_opt_in"] = json!(1);
        report["metrics"]["fusion_cache_bytes"] = json!(2 * GIB);
        report["metrics"]["fusion_vram_reserve_bytes"] = json!(GIB);
        report["metrics"]["gpu_sample_age_ms"] = report["metrics"]["ram_sample_age_ms"].clone();
        report["metrics"]["vram_free_bytes"] = json!(available);
        report["metrics"]["vram_total_bytes"] = json!(sensors.vram_total_bytes);
    }

    fn verify_claim(&self, w: &Worker, reply: &Value) -> Result<Assignment> {
        // Node provisions a distinct Fusion signing key over the pinned TLS
        // channel. Preserve the first verified key in the local Worker profile.
        let public_key = reply["public_key"].as_str().ok_or_else(invalid)?;
        let key = PublicIdentity::from_spki_b64(public_key)?;
        let envelope = canonical(&reply["task"])?;
        let claims = &reply["task"]["manifest"];
        let id = field::<AssignmentId>(&claims["assignment_id"])?;
        let scope = EvaluationScope {
            assignment: &id,
            device: w.device(),
            evaluation_id: claims["evaluation_id"].as_str().ok_or_else(invalid)?,
            operation: field::<EvaluationOperation>(&claims["operation"])?,
            backend: &Backend::Cuda,
            model: self.binding.model,
        };
        let assignment = verify_assignment(
            &envelope,
            &key,
            &scope,
            w.remote.now().try_into()?,
            &self.binding.runtime["runtime"],
        )?;
        if claims["runtime_evidence"] != self.binding.runtime
            || claims["source_repo"] != self.binding.source_repo
            || claims["model_provenance"]["source_repo"] != self.binding.source_repo
            || claims["source_revision"] != self.binding.source_revision
            || claims["model_variant"] != "cuda-nf4"
            || claims["dataset_manifest_sha256"] != json!(self.binding.dataset)
        {
            return Err(failure(
                ErrorCode::RuntimeMismatch,
                "evaluation fixture runtime or model binding differs",
            ));
        }
        w.store.pin_evaluation_authority(public_key)?;
        Ok(assignment)
    }
}

impl Worker {
    #[cfg(feature = "fault-injection")]
    pub fn enable_evaluation_fixture(&self, binding: EvaluationFixture) -> Result<()> {
        if self.started.load(Ordering::Acquire)
            || self.has_fusion_consent()
            || self.evaluation.is_some()
            || binding.runtime["backend"] != "cuda"
            || binding.runtime["runtime"]["kvalah"] != self.config.app_version
            || binding.runtime["runtime"]["torch"] != "synthetic-fixture"
            || !binding
                .source_revision
                .as_bytes()
                .iter()
                .all(u8::is_ascii_hexdigit)
            || binding.source_revision.len() != 40
        {
            return Err(failure(
                ErrorCode::ForbiddenScope,
                "Remote Evaluation fixture enrollment is invalid",
            ));
        }
        self.fixture_evaluation
            .set(FixtureLane {
                binding,
                outbox: self.store.evaluation_outbox()?,
            })
            .map_err(|_| {
                failure(
                    ErrorCode::Conflict,
                    "Remote Evaluation fixture lane already opened",
                )
            })
    }

    #[cfg(feature = "fault-injection")]
    pub(crate) async fn work_evaluation_fixture(&self, lane: &FixtureLane) -> Result<u64> {
        if !self.remote.evaluation.load(Ordering::Acquire) {
            return Ok(2_000);
        }
        let session = self.session()?;
        let recovery = lane.outbox.recover_evaluation(self.remote.now())?;
        if let Some(entry) = lane.outbox.pending()?.into_iter().next() {
            self.deliver_evaluation(&lane.outbox, &session, entry, &self.stop)
                .await?;
            return Ok(250);
        }
        if recovery {
            return Ok(500);
        }
        if !self
            .state
            .lock()
            .unwrap()
            .governor
            .decide(self.moment(), Phase::Admission, false, None)
            .run
        {
            self.phase("PAUSED", None);
            return Ok(500);
        }
        let reply = self.remote.post(&format!("{BASE}/claim"),json!({"session_id":session,"protocol_version":1,"consent":true,
            "backend":"cuda","model_sha256":lane.binding.model,"available_bytes":self.available_transfer()}),&self.stop).await?;
        if reply["task"].is_null() {
            self.phase("IDLE", None);
            return Ok(500);
        }
        let assignment = lane.verify_claim(self, &reply)?;
        let id = field::<AssignmentId>(&assignment.manifest()["assignment_id"])?;
        self.phase("PREPARING", Some(id.to_string()));
        let result = self
            .collect_evaluation_fixture(lane, &assignment, &session, &id)
            .await;
        match result {
            Ok(Some(entry)) => {
                self.deliver_evaluation(&lane.outbox, &session, entry, &self.stop)
                    .await?
            }
            Ok(None) => {}
            Err(error) => {
                let reason = match error.code() {
                    "LEASE_EXPIRED" | "STALE" => return Err(error),
                    "PAUSED" => "WORKER_STOPPED",
                    code => code,
                };
                eprintln!("evaluation fixture stopped for {id}: {error:?}");
                let binding = native::evaluation_reservation(&assignment, &id)?;
                if matches!(lane.outbox.has_ready_evaluation(&binding), Ok(false)) {
                    let released = self
                        .remote
                        .post(
                            &format!("{BASE}/{id}/release"),
                            json!({"session_id":session,"reason":reason}),
                            &self.stop,
                        )
                        .await;
                    if released.is_ok() {
                        lane.outbox.cancel_evaluation_reservation(&binding)?;
                    }
                }
                return Err(error);
            }
        }
        Ok(250)
    }

    async fn deliver_evaluation(
        &self,
        outbox: &FileOutbox,
        session: &SessionId,
        entry: OutboxEntry,
        stop: &CancellationToken,
    ) -> Result<()> {
        let invalid = || failure(ErrorCode::HashMismatch, "saved evaluation receipt changed");
        if entry.bytes > MIB {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        outbox
            .bytes(entry.key)?
            .take(MIB + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| invalid())?;
        if bytes.len() as u64 != entry.bytes || sha256(&bytes) != entry.payload_sha256 {
            return Err(invalid());
        }
        let envelope: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let proof = verify_envelope(&bytes, self.remote.public_key())?;
        let record = &envelope["record"];
        let id = field::<AssignmentId>(&record["assignment_id"])?;
        let saved: Value =
            serde_json::from_slice(&outbox.record(entry.key)?).map_err(|_| invalid())?;
        let signer = self.store.evaluation_signer()?;
        let authority = evaluation_authority(self.enrollment(), signer.digest())?;
        // Legacy outboxes belong to the immutable enrollment of their own profile.
        let saved_authority = match saved.get("evaluation_authority") {
            Some(value) => field(value)?,
            None => evaluation_authority(&self.store.enrollment()?, signer.digest())?,
        };
        if proof.kind() != &EnvelopeKind::Record
            || saved["scope"] != "fusion-evaluation"
            || saved["task"]["task_id"] != id.as_str()
            || saved["task"]["lease_id"] != id.as_str()
            || saved["evaluation_id"] != record["evaluation_id"]
            || !record["evaluation_id"].is_string()
            || record["device_id"] != self.device().as_str()
            || saved_authority != authority
        {
            return Err(invalid());
        }
        let status = self
            .remote
            .get(&status_path(&id, "status", session), stop)
            .await?;
        if status["assignment_id"] != id.as_str()
            || status["evaluation_id"] != record["evaluation_id"]
        {
            return Err(invalid());
        }
        let observed = match status["status"].as_str() {
            Some("COMPLETE") => status,
            Some("EXPIRED" | "CANCELLED" | "RESTART_REQUIRED") => {
                if status["status"] == "RESTART_REQUIRED" {
                    verify_restart(&status, &saved, record, &signer, session)?;
                }
                let active = self.session.lock().unwrap();
                if !active.as_ref().is_some_and(|s| {
                    &s.session_id == session && s.state == crate::Registration::Active
                }) || stop.is_cancelled()
                {
                    return Err(failure(
                        ErrorCode::SessionSuperseded,
                        "evaluation authority changed during status request",
                    ));
                }
                outbox.retire_evaluation(entry.key, &status, Timestamp::try_from(wall_ms())?)?;
                let terminal = if status["status"] == "CANCELLED" {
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
            Some("LEASED") => {
                if stop.is_cancelled() || self.session()? != *session {
                    return Err(failure(
                        ErrorCode::SessionSuperseded,
                        "evaluation authority changed during status request",
                    ));
                }
                self.authorize_transfer(entry.bytes).await?;
                let ack = self
                    .remote
                    .post(
                        &format!("{BASE}/{id}/receipt"),
                        json!({"session_id":session,"envelope":envelope}),
                        stop,
                    )
                    .await?;
                if self.inject_fault(FaultPoint::AfterCommit) {
                    return Ok(());
                }
                ack
            }
            _ => return Err(invalid()),
        };
        let active = self.session.lock().unwrap();
        if stop.is_cancelled()
            || !active.as_ref().is_some_and(|active| {
                &active.session_id == session && active.state == crate::Registration::Active
            })
        {
            return Err(failure(
                ErrorCode::SessionSuperseded,
                "Evaluation delivery authority changed",
            ));
        }
        if observed["status"] == "COMPLETE"
            && observed["receipt_sha256"] == json!(entry.payload_sha256)
        {
            self.remember_evaluation_preflight(&envelope, &bytes)?;
        }
        outbox.acknowledge_evaluation(entry.key, &observed, Timestamp::try_from(wall_ms())?)?;
        let mut state = self.state.lock().unwrap();
        state.snapshot.committed += 1;
        if record["status"] == "COMPLETE" && record["passes"].is_array() {
            Self::research_terminal(&mut state.snapshot, id.as_str(), "succeeded");
        }
        Ok(())
    }

    #[cfg(feature = "fault-injection")]
    async fn collect_evaluation_fixture(
        &self,
        lane: &FixtureLane,
        job: &Assignment,
        session: &SessionId,
        id: &AssignmentId,
    ) -> Result<Option<OutboxEntry>> {
        let f = job.manifest();
        let started = Instant::now();
        let renewal = self
            .remote
            .post(
                &format!("{BASE}/{id}/renew"),
                json!({"session_id":session,"phase":"DOWNLOADING","rows":0}),
                &self.stop,
            )
            .await?;
        let expiry = self.evaluation_expiry(&renewal, f)?;
        let permit =
            self.reserve_evaluation(f, id, expiry, 256, self.config.disk_available_bytes)?;
        let binding = native::evaluation_reservation(job, id)?;
        let result = async {
            lane.outbox
                .reserve_evaluation(&binding, self.remote.now())?;
            lane.outbox.mark_evaluation_running(&binding)?;
            self.state.lock().unwrap().snapshot.evaluation_invocations += 1;
            self.run_evaluation_fixture(job, session, id, expiry, &permit, started)
                .await
        }
        .await;
        self.state
            .lock()
            .unwrap()
            .governor
            .release_quiesced(&permit);
        self.journal_evaluation(&lane.outbox, job, id, result?, &binding)
    }

    fn journal_evaluation(
        &self,
        outbox: &FileOutbox,
        job: &Assignment,
        id: &AssignmentId,
        record: Value,
        reservation: &kvalah_storage::EvaluationReservation,
    ) -> Result<Option<OutboxEntry>> {
        let f = job.manifest();
        let envelope = self.remote.sign_evaluation(record)?;
        let bytes = canonical(&envelope)?;
        if f["operation"] == "preflight" {
            job.verify_preflight(
                &bytes,
                self.remote.public_key(),
                self.remote.now().try_into()?,
            )?;
        } else {
            job.verify_receipt(&bytes, self.remote.public_key())?;
        }
        if self.inject_fault(FaultPoint::BeforeJournal) {
            return Ok(None);
        }
        let payload = sha256(&bytes);
        let key = sha256(format!("kc2-update|{id}|{id}|{payload}").as_bytes());
        let metadata = json!({"scope":"fusion-evaluation","key":key,"task":{"task_id":id,"lease_id":id},
            "evaluation_id":f["evaluation_id"],"evaluation_authority":evaluation_authority(self.enrollment(),self.store.evaluation_authority()?)?,
            "assignment_binding":{"sha256":sha256(&canonical(f)?),"generation":f["lease_expires_at"]},
            "bytes":bytes.len(),"payload_sha256":payload,"created_at":wall_ms(),"state":"pending"});
        let metadata = canonical(&metadata)?;
        let entry = outbox.put_reserved_evaluation_before_publish(
            reservation,
            &metadata,
            &bytes,
            || {
                if self.inject_fault(FaultPoint::EvaluationBeforeMetadata) {
                    return Err(kvalah_core::KvalahError::new(
                        ErrorCode::Unavailable,
                        "evaluation metadata publication interrupted after receipt sync",
                    ));
                }
                Ok(())
            },
        )?;
        if self.inject_fault(FaultPoint::AfterJournal) {
            return Ok(None);
        }
        Ok(Some(entry))
    }

    fn evaluation_expiry(&self, reply: &Value, f: &Value) -> Result<u64> {
        if !matches!(reply["control"]["state"].as_str(), None | Some("RUNNING")) {
            return Err(failure(
                ErrorCode::Paused,
                "Coordinator evaluation control is paused",
            ));
        }
        reply["expires"]
            .as_u64()
            .filter(|expires| {
                *expires > self.remote.now()
                    && f["expiration"].as_u64().is_some_and(|max| *expires <= max)
            })
            .ok_or_else(|| failure(ErrorCode::LeaseExpired, "evaluation lease unavailable"))
    }

    fn reserve_evaluation(
        &self,
        f: &Value,
        id: &AssignmentId,
        expiry: u64,
        context: u16,
        disk_available: u64,
    ) -> Result<ResourcePermit> {
        let at = self.moment();
        let mut state = self.state.lock().unwrap();
        let shared = self.evaluation.is_some();
        let mut capacity = self.config.capacity;
        if shared {
            let reserve = state.governor.policy().ram_reserve_bytes();
            capacity.ram_bytes = self.shared_ram_limit(&mut state, reserve);
            capacity.cpu_millicores = self.shared_cpu_budget();
        }
        let s = &state.sensors;
        let ram = field(&f["memory_requirements"]["ram_bytes"])?;
        let vram = field(&f["memory_requirements"]["vram_bytes"])?;
        let disk = f["memory_requirements"]["disk_bytes"].as_u64().unwrap_or(0);
        let fingerprint = field(&f["runtime_evidence"]["fingerprint"])?;
        let model = field(&f["model_sha256"])?;
        let backend: Backend = field(&f["backend"])?;
        let policy = state.governor.policy();
        let requirements = Requirement {
            workload: Workload::Evaluation,
            backend: backend.clone(),
            runtime: Some(fingerprint),
            model: Some(model),
            context: field(&f["context"])?,
            ram_bytes: ram,
            vram_bytes: vram,
            disk_bytes: disk,
            traffic_bytes: 0,
            calibration: None,
        };
        let age = s
            .ram_observed_at
            .and_then(|time| at.wall_ms.checked_sub(time));
        let ram_reserve = (policy.min_free_ram_gib * GIB as f64).ceil() as u64;
        let ram_reserve = if backend == Backend::Mlx {
            ram_reserve.max(768 << 20)
        } else {
            ram_reserve
        };
        let vram_reserve = (policy.min_free_vram_gib * GIB as f64).ceil() as u64;
        let available = s
            .vram_total_bytes
            .zip(s.vram_used_bytes)
            .map(|(total, used)| total.saturating_sub(used));
        let device = DeviceSnapshot {
            approved: state.snapshot.ready,
            drained: false,
            consent: true,
            allowed_workloads: vec![Workload::Evaluation],
            heartbeat_at: state.snapshot.last_heartbeat_at_ms,
            transport_age_ms: Some(0),
            backend: Some(backend),
            runtime: Some(fingerprint),
            runtime_observed_at: state.snapshot.last_heartbeat_at_ms,
            model: Some(model),
            calibration_key: None,
            preflight_ok: true,
            preflight_context: Some(context),
            ram_sample_age_ms: age,
            gpu_sample_age_ms: age,
            ram_available: s.ram_available_bytes,
            ram_reserve: Some(ram_reserve),
            vram_free: available,
            vram_reserve: Some(vram_reserve),
            worker_limit: policy.max_worker_mem_gib.map(|n| (n * GIB as f64) as u64),
            memory_pressure: s.memory_pressure.unwrap_or(MemoryPressure::Unknown),
            temperature_c: s.temperature_c,
            temperature_limit_c: Some(policy.temp_limit_c),
            disk_available: Some(disk_available),
            traffic_remaining: Some(
                self.traffic_capacity(&state)
                    .saturating_sub(self.traffic_used()),
            ),
            cpu_budget_pct: Some(policy.cpu_target_pct),
            gpu_duty_pct: Some(policy.gpu_target_pct),
            governor_allowed: true,
            busy: false,
        };
        let demand = Demand {
            resources: Resources {
                cpu_millicores: if shared {
                    capacity
                        .cpu_millicores
                        .saturating_sub(self.transfer_cpu_budget())
                        .max(1)
                } else {
                    100
                },
                gpu_slots: 1,
                ram_bytes: ram,
                vram_bytes: vram,
                ..Resources::default()
            },
            priority: 0,
            preemptible: true,
            resident_model: None,
        };
        Ok(state.governor.reserve_resources(
            PermitRequest {
                resource: "local-compute",
                job: id.as_str(),
                requirement: &requirements,
                device: &device,
                deadline_ms: at.monotonic_ms
                    + expiry.saturating_sub(self.remote.now()).min(120_000),
            },
            demand,
            capacity,
            at,
        )?)
    }

    #[cfg(feature = "fault-injection")]
    fn evaluation_permit(&self, permit: &ResourcePermit, expires: u64) -> Result<()> {
        if self.remote.now() >= expires || self.stop.is_cancelled() {
            return Err(failure(
                ErrorCode::LeaseExpired,
                "evaluation lease is unavailable",
            ));
        }
        let at = self.moment();
        let mut state = self.state.lock().unwrap();
        if !state.governor.resource_active(permit, at)
            || !state.governor.decide(at, Phase::Compute, false, None).run
        {
            return Err(failure(
                ErrorCode::Paused,
                "local Governor paused evaluation fixture",
            ));
        }
        Ok(())
    }

    #[cfg(feature = "fault-injection")]
    async fn run_evaluation_fixture(
        &self,
        job: &Assignment,
        session: &SessionId,
        id: &AssignmentId,
        expiry: u64,
        permit: &ResourcePermit,
        started: Instant,
    ) -> Result<Value> {
        let f = job.manifest();
        let split = if job.split() == Split::Test {
            "test"
        } else {
            "validation"
        };
        let mut record = serde_json::Map::new();
        for key in [
            "assignment_id",
            "evaluation_id",
            "device_id",
            "model_sha256",
            "checkpoint_sha256",
            "validation_sha256",
            "dataset_manifest_sha256",
            "backend",
            "source_revision",
            "quantization",
            "evaluation_mode",
            "runtime_evidence",
            "rows_sha256",
        ] {
            if let Some(value) = f.get(key) {
                record.insert(key.into(), value.clone());
            }
        }
        record.insert("split".into(), json!(split));
        let mut record = Value::Object(record);
        if f["operation"] == "preflight" {
            let mut samples = Vec::new();
            for residency in ["cold", "warm"] {
                self.evaluation_permit(permit, expiry)?;
                let available = self
                    .state
                    .lock()
                    .unwrap()
                    .sensors
                    .ram_available_bytes
                    .ok_or_else(invalid)?;
                samples.push(json!({"residency":residency,"allocator_peak_bytes":400_000_000,
                    "process_peak_bytes":200_000_000,"process_baseline_bytes":80_000_000,
                    "system_available_start_bytes":available,"system_available_min_bytes":available,"memory_pressure":"normal"}));
            }
            record["version"] = json!(1);
            record["method"] = json!("fusion-evaluation-cold-warm-v1");
            record["profile"] = f["memory_profile"].clone();
            record["recorded_at"] = json!(self.remote.now());
            record["expires_at"] = json!(self.remote.now() + 7 * 86_400_000 - 1000);
            record["samples"] = json!(samples);
            return Ok(record);
        }
        let mut rows = Value::Null;
        for artifact in f["artifacts"].as_array().ok_or_else(invalid)? {
            let layout: StreamLayout = field(
                &json!({"sha256":artifact["sha256"],"bytes":artifact["bytes"],
                "chunk_bytes":artifact["chunk_bytes"],"parts":artifact["parts"]}),
            )?;
            let data = self
                .fixture_artifact(
                    layout,
                    evaluation_artifact(&artifact["kind"])?.0,
                    session,
                    id,
                    expiry,
                    permit,
                )
                .await?;
            if artifact["kind"] == split {
                rows = serde_json::from_slice(&data).map_err(|_| invalid())?;
            }
        }
        let entries = rows["rows"].as_array().ok_or_else(invalid)?;
        if rows["split"] != split || f["expected_rows"] != entries.len() {
            return Err(invalid());
        }
        let context = f["context"].as_u64().ok_or_else(invalid)?;
        let mut tokens = 0;
        for row in entries {
            self.evaluation_permit(permit, expiry)?;
            let masks = row["target_mask"].as_array().ok_or_else(invalid)?;
            let ids = row["input_ids"].as_array().ok_or_else(invalid)?;
            if ids.len() != masks.len()
                || ids.len() as u64 > context
                || ids.len() < 2
                || ids.iter().any(|t| t.as_u64().is_none())
            {
                return Err(invalid());
            }
            for mask in masks.iter().skip(1) {
                match (mask.as_u64(), mask.as_bool()) {
                    (Some(1), _) | (_, Some(true)) => tokens += 1,
                    (Some(0), _) | (_, Some(false)) => {}
                    _ => return Err(invalid()),
                }
            }
        }
        if f["expected_supervised_tokens"] != tokens {
            return Err(failure(
                ErrorCode::TokenMismatch,
                "evaluation fixture token count differs",
            ));
        }
        let modes = match f["evaluation_mode"].as_str() {
            Some("paired") => &["candidate", "bare"][..],
            Some("candidate") => &["candidate"][..],
            Some("bare") => &["bare"][..],
            _ => return Err(invalid()),
        };
        record["status"] = json!("COMPLETE");
        record["runtime"] = f["runtime_evidence"]["runtime"].clone();
        record["passes"] = json!(modes.iter().map(|mode|json!({"mode":mode,"rows":entries.len(),"supervised_tokens":tokens,
            "sum_nll":2.0*tokens as f64,"elapsed_ms":0,"compute_ms":0,"finite_logits":true,"finite_loss":true,"correct_tokens":0})).collect::<Vec<_>>());
        record["model_load_ms"] = json!(0);
        record["allocator_peak_bytes"] = json!(100);
        record["process_peak_bytes"] = json!(200);
        record["wall_ms"] = json!(started.elapsed().as_secs_f64() * 1000.0);
        record["memory_pressure"] = json!("normal");
        record["governor_events"] = json!([]);
        self.evaluation_permit(permit, expiry)?;
        Ok(record)
    }

    #[cfg(feature = "fault-injection")]
    async fn fixture_artifact(
        &self,
        layout: StreamLayout,
        slot: &'static str,
        session: &SessionId,
        id: &AssignmentId,
        expiry: u64,
        permit: &ResourcePermit,
    ) -> Result<Vec<u8>> {
        let size = layout.bytes;
        let file = self
            .receive_artifact(
                layout,
                slot,
                DATA_LIMIT,
                &self.stop,
                || {
                    self.evaluation_permit(permit, expiry)?;
                    Ok(std::time::Duration::from_millis(
                        expiry.saturating_sub(self.remote.now()),
                    ))
                },
                |part| status_path(id, &format!("parts/{}", part.sha256), session),
            )
            .await?;
        crate::artifact::into_small_bytes(file, size).await
    }
}
