use super::*;
use crate::{EvaluationSample, Phase};
use kvalah_fusion::evaluation::verify_calibration;
use kvalah_python::{NativeEvaluation, Supervisor};
use kvalah_storage::{EvaluationRecovery, EvaluationReservation};
use kvalah_transport::CancellationToken;
use serde::Deserialize;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MODEL_REPO: &str = "mistralai/Ministral-3-3B-Instruct-2512-BF16";
const MODEL_REVISION: &str = "ef287ce8b4b5f858eaf679e9d6402265beb8624f";

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationModel {
    pub directory: PathBuf,
    pub files_digest: Sha256Digest,
    pub backend: Backend,
    pub max_context: u16,
}

impl EvaluationModel {
    pub(crate) fn backend_name(&self) -> &'static str {
        if self.backend == Backend::Cuda {
            "cuda"
        } else {
            "mlx"
        }
    }

    fn variant(&self) -> &'static str {
        if self.backend == Backend::Cuda {
            "cuda-nf4"
        } else {
            "mlx-4bit"
        }
    }
}

pub(crate) struct NativeLane {
    pub model: EvaluationModel,
}

impl NativeLane {
    pub fn open(model: &EvaluationModel) -> Result<Self> {
        let platform = match model.backend {
            Backend::Cuda => cfg!(windows),
            Backend::Mlx => cfg!(all(target_os = "macos", target_arch = "aarch64")),
            _ => false,
        };
        if !platform
            || !model.directory.is_absolute()
            || !model.directory.is_dir()
            || !(2..=8192).contains(&model.max_context)
        {
            return Err(failure(
                ErrorCode::SetupRequired,
                "Invalid local native Evaluation configuration",
            ));
        }
        Ok(Self {
            model: model.clone(),
        })
    }

    pub fn python(&self, scratch: PathBuf) -> NativeEvaluation {
        NativeEvaluation {
            backend: self.model.backend.clone(),
            model: self.model.directory.clone(),
            scratch,
        }
    }

    pub fn heartbeat(
        &self,
        report: &mut Value,
        runtime: &crate::Runtime,
        sample: &EvaluationSample,
        policy: &kvalah_governor::Policy,
    ) {
        let evidence = &runtime.evidence;
        report["capabilities"] = json!({"backend":self.model.backend,"fusion_evaluation_v1":true,
            "fusion_reliable_v1":true,"preflight_ok":true,"preflight_max_length":self.model.max_context,
            "unified_memory":self.model.backend==Backend::Mlx,"runtime":evidence["runtime"],
            "runtime_check":{"evidence":evidence,"app_version":evidence["runtime"]["kvalah"],"checked_at":runtime.checked_ms},
            "variants":[{"profile_id":"ministral3b-ffa-r8-v1","variant_id":self.model.variant(),"files_digest":self.model.files_digest}]});
        if let Some(binding) = runtime
            .cuda_uuid
            .as_deref()
            .and_then(kvalah_fusion::evaluation::cuda_hardware)
        {
            report["capabilities"]["evaluation_hardware"] = binding;
        }
        let metrics = sample.metrics(policy, wall_ms());
        if let (Some(target), Some(items)) =
            (report["metrics"].as_object_mut(), metrics.as_object())
        {
            target.extend(items.clone());
        }
        report["metrics"]["fusion_opt_in"] = json!(1);
        report["metrics"]["fusion_cache_bytes"] = report["metrics"]["disk_free_bytes"].clone();
        report["metrics"]["fusion_temp_limit"] = json!(policy.temp_limit_c);
        report["metrics"]["fusion_transport_age_ms"] = json!(0);
    }

    fn verify(&self, worker: &Worker, response: &Value) -> Result<Assignment> {
        let announced = response["public_key"].as_str().ok_or_else(invalid)?;
        let key = PublicIdentity::from_spki_b64(announced)?;
        if key.digest() != PublicIdentity::from_spki_b64(&worker.link.coordinator_key)?.digest() {
            return Err(failure(
                ErrorCode::BadSignature,
                "Evaluation Coordinator differs from the pinned identity",
            ));
        }
        let claims = &response["task"]["manifest"];
        let id = field::<AssignmentId>(&claims["assignment_id"])?;
        let scope = EvaluationScope {
            assignment: &id,
            device: worker.device(),
            evaluation_id: claims["evaluation_id"].as_str().ok_or_else(invalid)?,
            operation: field(&claims["operation"])?,
            backend: &self.model.backend,
            model: self.model.files_digest,
        };
        let state = worker.state.lock().unwrap();
        let runtime = state
            .runtime
            .as_ref()
            .filter(|_| state.runtime_fresh(wall_ms()))
            .ok_or_else(invalid)?;
        let hardware = runtime
            .cuda_uuid
            .as_deref()
            .and_then(kvalah_fusion::evaluation::cuda_hardware);
        if claims["runtime_evidence"] != runtime.evidence
            || (self.model.backend == Backend::Cuda && hardware.is_none())
            || claims["evaluation_hardware"] != hardware.unwrap_or(Value::Null)
            || claims["model_variant"] != self.model.variant()
            || claims["source_repo"] != MODEL_REPO
            || claims["source_revision"] != MODEL_REVISION
            || claims["context"].as_u64().is_none_or(|n| {
                n > u64::from(self.model.max_context)
                    || worker.local_preflight.get().is_some()
                        && n != u64::from(self.model.max_context)
            })
        {
            return Err(failure(
                ErrorCode::RuntimeMismatch,
                "Evaluation contract differs from the loaded model or runtime",
            ));
        }
        let job = verify_assignment(
            &canonical(&response["task"])?,
            &key,
            &scope,
            worker.remote.now().try_into()?,
            &runtime.evidence["runtime"],
        )?;
        drop(state);
        if worker.local_preflight.get().is_some() && claims["operation"] == "evaluate" {
            let wanted = claims["memory_requirements"]["calibration_id"].as_str();
            let tested = worker.current_evaluation_calibrations(self)?;
            if !tested.iter().any(|entry| {
                Some(entry.id.as_str()) == wanted && entry.profile == claims["memory_profile"]
            }) {
                return Err(failure(
                    ErrorCode::PreflightFailed,
                    "No fresh approved Evaluation preflight for the signed execution profile",
                ));
            }
        }
        worker.store.pin_evaluation_authority(announced)?;
        Ok(job)
    }
}

struct Lease {
    session: SessionId,
    expires: Mutex<(u64, Instant)>,
    progress: Mutex<Value>,
    compute: Mutex<Option<ResourcePermit>>,
    stop: CancellationToken,
    reachable: AtomicBool,
}

pub(super) fn evaluation_reservation(
    job: &Assignment,
    id: &AssignmentId,
) -> Result<EvaluationReservation> {
    let f = job.manifest();
    Ok(EvaluationReservation {
        assignment_id: id.clone(),
        assignment_sha256: sha256(&canonical(f)?),
        generation: field(&f["lease_expires_at"])?,
        expires_at: field(&f["expiration"])?,
    })
}

impl Lease {
    fn new(worker: &Worker, session: &SessionId, expires: u64) -> Self {
        let deadline =
            Instant::now() + Duration::from_millis(expires.saturating_sub(worker.remote.now()));
        Self {
            session: session.clone(),
            expires: Mutex::new((expires, deadline)),
            progress: Mutex::new(json!({"phase":"DOWNLOADING","rows":0})),
            compute: Mutex::new(None),
            stop: worker.native_evaluation_stop.child_token(),
            reachable: AtomicBool::new(true),
        }
    }

    fn remaining(&self, worker: &Worker) -> Result<u64> {
        if worker.session()? != self.session {
            return Err(failure(
                ErrorCode::SessionSuperseded,
                "Evaluation session no longer owns the workload",
            ));
        }
        let (server, local) = *self.expires.lock().unwrap();
        let left = server
            .saturating_sub(worker.remote.now())
            .min(local.saturating_duration_since(Instant::now()).as_millis() as u64);
        if left == 0 || self.stop.is_cancelled() {
            return Err(failure(
                ErrorCode::LeaseExpired,
                "Evaluation lease no longer owns the workload",
            ));
        }
        Ok(left)
    }

    fn phase(&self, phase: &str) {
        self.progress.lock().unwrap()["phase"] = json!(phase);
    }
}

struct Observations {
    initial: Vec<u64>,
    minimum: Vec<u64>,
    governor_events: Vec<Value>,
    verification_ms: u64,
    placement_ms: u64,
    gpu_operation_ms: u64,
    duty_wait_ms: u64,
    rows: u64,
}

impl Observations {
    fn new() -> Self {
        Self {
            initial: Vec::new(),
            minimum: Vec::new(),
            governor_events: Vec::new(),
            verification_ms: 0,
            placement_ms: 0,
            gpu_operation_ms: 0,
            duty_wait_ms: 0,
            rows: 0,
        }
    }

    fn start_sample(&mut self, available: u64, residency: &Value) -> Result<()> {
        let expected = match self.initial.len() {
            0 => "cold",
            1 => "warm",
            _ => return Err(invalid()),
        };
        if residency != expected {
            return Err(invalid());
        }
        self.initial.push(available);
        self.minimum.push(available);
        Ok(())
    }

    fn row(&mut self, event: &Value, plan: &Value) -> Result<u64> {
        let preflight = plan["operation"] == "preflight";
        let passes: &[&str] = match plan["evaluation_mode"].as_str() {
            Some("bare") => &["bare"],
            Some("candidate") => &["candidate"],
            Some("paired") => &["candidate", "bare"],
            _ => return Err(invalid()),
        };
        let rows_per_pass = if preflight {
            1
        } else {
            field::<u64>(&plan["expected_rows"])?
        };
        let rows_in_group = rows_per_pass * passes.len() as u64;
        let row = field::<u64>(&event["rows"])?;
        if row == 0 || row > rows_in_group {
            return Err(invalid());
        }
        let residency = if preflight {
            self.initial.len().checked_sub(1).ok_or_else(invalid)? as u64
        } else {
            0
        };
        let pass = row
            .checked_sub(1)
            .and_then(|row| passes.get((row / rows_per_pass) as usize));
        let global = row + residency * rows_in_group;
        if global != self.rows + 1 || pass.is_none_or(|pass| event["pass"] != *pass) {
            return Err(invalid());
        }
        self.rows = global;
        Ok(global)
    }

    fn timing(&self) -> Value {
        json!({"verification_wall_ms":self.verification_ms,"placement_wall_ms":self.placement_ms,
            "charged_gpu_operation_ms":self.gpu_operation_ms,"duty_wait_ms":self.duty_wait_ms})
    }
}

struct Timeline {
    stage: &'static str,
    since: Instant,
    progress: Instant,
    residency: &'static str,
    pass: Value,
}

impl Timeline {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            stage: "VERIFYING_RUNTIME",
            since: now,
            progress: now,
            residency: "cold",
            pass: Value::Null,
        }
    }

    fn enter(&mut self, stage: &'static str) {
        let now = Instant::now();
        if self.stage != stage {
            self.stage = stage;
            self.since = now;
        }
        self.progress = now;
    }

    fn snapshot(
        &self,
        lease: &Lease,
        rows: u64,
        remaining: u64,
        wait: u64,
        pending: Option<u64>,
    ) -> Value {
        let phase = self.stage;
        let online = lease.reachable.load(Ordering::Acquire);
        let schedule = kvalah_scheduler::step_window(pending.is_some(), online, wait, remaining);
        json!({"phase":phase,"residency":self.residency,"pass":self.pass,"rows":rows,
            "stage_elapsed_ms":self.since.elapsed().as_millis() as u64,
            "last_progress_age_ms":self.progress.elapsed().as_millis() as u64,
            "remaining_lease_ms":remaining,"remaining_duty_wait_ms":wait,"pending_permit":pending,
            "wait_reason":schedule.wait_reason,
            "earliest_permit_in_ms":schedule.earliest_permit_ms,
            "scheduler_state":match schedule.wait_reason {
                Some("GPU_DUTY_CYCLE")=>"WAITING_FOR_DUTY_CYCLE",
                Some(_)=>"WAITING_FOR_RENEWAL",
                None if phase=="EVALUATING"=>"EXECUTING",
                _=>"LOADING"}})
    }
}

const PREFLIGHT_HISTORY: &str = "native-evaluation-preflights.json";
const PREFLIGHT_LIMIT: usize = 16;
const PREFLIGHT_BYTES: usize = 512 << 10;

struct LocalCalibration {
    id: String,
    profile: Value,
}

impl Worker {
    fn calibration_history(&self) -> Result<Vec<Value>> {
        let dir = self.store.storage_pause_directory()?;
        let history = dir
            .read(PREFLIGHT_HISTORY, PREFLIGHT_BYTES as u64)?
            .map(|bytes| serde_json::from_slice::<Vec<Value>>(&bytes).map_err(|_| invalid()))
            .transpose()?
            .unwrap_or_default();
        if history.len() > PREFLIGHT_LIMIT {
            return Err(invalid());
        }
        Ok(history)
    }

    fn current_evaluation_calibrations(&self, lane: &NativeLane) -> Result<Vec<LocalCalibration>> {
        let device = self.device().as_str();
        let now: Timestamp = self.remote.now().try_into()?;
        let present = {
            let state = self.state.lock().unwrap();
            state
                .runtime
                .as_ref()
                .filter(|_| state.runtime_fresh(wall_ms()))
                .map(|runtime| {
                    (
                        runtime.evidence["fingerprint"].clone(),
                        runtime
                            .cuda_uuid
                            .as_deref()
                            .and_then(kvalah_fusion::evaluation::cuda_hardware),
                    )
                })
        };
        let Some((fingerprint, hardware)) = present else {
            return Ok(Vec::new());
        };
        if lane.model.backend == Backend::Cuda && hardware.is_none() {
            return Ok(Vec::new());
        }
        let history = self.calibration_history()?;
        Ok(history
            .into_iter()
            .filter_map(|envelope| {
                let proof = verify_calibration(
                    &canonical(&envelope).ok()?,
                    self.remote.public_key(),
                    device,
                    now,
                )
                .ok()?;
                let record = proof.record();
                let profile = &record["profile"];
                (record["runtime_evidence"]["fingerprint"] == fingerprint
                    && profile.get("hardware") == hardware.as_ref()
                    && profile["backend"] == lane.model.backend_name()
                    && profile["model_sha256"]
                        .as_str()?
                        .parse::<Sha256Digest>()
                        .ok()?
                        == lane.model.files_digest
                    && profile["context"].as_u64()? == u64::from(lane.model.max_context))
                .then(|| LocalCalibration {
                    id: proof.id().to_string(),
                    profile: profile.clone(),
                })
            })
            .collect())
    }

    pub(super) fn remember_evaluation_preflight(
        &self,
        envelope: &Value,
        bytes: &[u8],
    ) -> Result<()> {
        if !self.config.evaluation_delivery_opt_in
            || envelope["record"]["method"] != "fusion-evaluation-cold-warm-v1"
        {
            return Ok(());
        }
        let now = self.remote.now();
        if envelope["record"]["expires_at"]
            .as_u64()
            .is_some_and(|end| end <= now)
        {
            return Ok(());
        }
        let verified = verify_calibration(
            bytes,
            self.remote.public_key(),
            self.device().as_str(),
            now.try_into()?,
        )?;
        let mut history = self.calibration_history()?;
        history.retain(|record| {
            record["record"]["profile"] != verified.record()["profile"]
                && record["record"]["expires_at"]
                    .as_u64()
                    .is_some_and(|end| end > now)
        });
        if history.len() == PREFLIGHT_LIMIT {
            history.remove(0);
        }
        history.push(envelope.clone());
        let data = serde_json::to_vec(&history).map_err(|_| invalid())?;
        if data.len() > PREFLIGHT_BYTES {
            return Err(invalid());
        }
        self.store
            .storage_pause_directory()?
            .replace(PREFLIGHT_HISTORY, &data)?;
        Ok(())
    }

    async fn read_evaluation_outbox(
        &self,
        outbox: &Arc<FileOutbox>,
    ) -> Result<(bool, Option<OutboxEntry>)> {
        let outbox = outbox.clone();
        tokio::task::spawn_blocking(move || {
            let reserved = outbox.recover_native_evaluation()?;
            Ok((reserved, outbox.pending()?.into_iter().next()))
        })
        .await
        .map_err(|_| failure(ErrorCode::Unavailable, "Evaluation outbox reader stopped"))?
    }

    pub(crate) fn evaluation_sample(&self, lane: &NativeLane) -> Result<EvaluationSample> {
        let uuid = self
            .state
            .lock()
            .unwrap()
            .runtime
            .as_ref()
            .and_then(|r| r.cuda_uuid.clone());
        EvaluationSample::read(&lane.model.backend, uuid.as_deref(), wall_ms()).map_err(Into::into)
    }

    pub(crate) async fn work_native_evaluation(&self, lane: &NativeLane) -> Result<u64> {
        let outbox = self.evaluation_outbox.as_ref().ok_or_else(invalid)?;
        let (reserved, pending) = self.read_evaluation_outbox(outbox).await?;
        if reserved || pending.is_some() {
            self.phase("AWAITING_DELIVERY", None);
            return Ok(500);
        }
        if !self.remote.evaluation.load(Ordering::Acquire) {
            return Ok(2_000);
        }
        let session = self.session()?;
        let sample = self.evaluation_sample(lane)?;
        self.install_sensors(sample.sensors);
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
        let mut request = json!({"session_id":session,"protocol_version":1,"consent":true,
            "backend":lane.model.backend,"model_sha256":lane.model.files_digest,"available_bytes":self.available_transfer()});
        let requires_preflight = self.local_preflight.get().is_some();
        let mut needs_preflight = false;
        if requires_preflight {
            let current = self.current_evaluation_calibrations(lane)?;
            needs_preflight = current.is_empty();
            request["calibration_ids"] =
                json!(current.iter().map(|entry| &entry.id).collect::<Vec<_>>());
            request["evaluation_context"] = json!(lane.model.max_context);
            self.state.lock().unwrap().snapshot.evaluation_preflights = current.len();
        }
        let reply = self
            .remote
            .post(
                &format!("{BASE}/claim"),
                request,
                &self.native_evaluation_stop,
            )
            .await?;
        if requires_preflight {
            let approved = reply["approved_calibration_ids"]
                .as_array()
                .map_or(0, Vec::len);
            self.state
                .lock()
                .unwrap()
                .snapshot
                .evaluation_approved_preflights = approved;
            needs_preflight |= approved == 0;
        }
        if reply["task"].is_null() {
            let phase = if needs_preflight {
                "EVALUATION_PREFLIGHT_REQUIRED"
            } else {
                "IDLE"
            };
            self.phase(phase, None);
            self.lane_update(|role| role.progress = reply.get("decision").cloned());
            return Ok(500);
        }
        let job = lane.verify(self, &reply)?;
        let id: AssignmentId = field(&job.manifest()["assignment_id"])?;
        let recovery = EvaluationRecovery {
            version: 1,
            assignment: reply["task"].clone(),
            authority: evaluation_authority(self.enrollment(), self.store.evaluation_authority()?)?,
            original_session: session.clone(),
        };
        self.phase("PREPARING", Some(id.to_string()));
        self.lane_update(|role| role.generation = job.manifest()["lease_expires_at"].as_u64());
        let result = self
            .native_evaluation(lane, &job, &id, &session, recovery)
            .await;
        match result {
            Ok(_) => {
                self.phase("IDLE", None);
                Ok(250)
            }
            Err(error) => {
                let binding = evaluation_reservation(&job, &id)?;
                if !matches!(error.code(), "LEASE_EXPIRED" | "STALE")
                    && self.session().is_ok_and(|active| active == session)
                    && self.snapshot().python_pid.is_none()
                    && matches!(outbox.unsealed_evaluation(), Ok(None))
                    && matches!(outbox.has_ready_evaluation(&binding), Ok(false))
                {
                    // Admission can stop before an outbox reservation exists.
                    // Retain the current operation's authorized release in that case.
                    let reason = if error.code() == "PAUSED" {
                        "WORKER_STOPPED"
                    } else {
                        error.code()
                    };
                    let _ = Box::pin(self.remote.post(
                        &format!("{BASE}/{id}/release"),
                        json!({"session_id":session,"reason":reason}),
                        &self.stop,
                    ))
                    .await;
                }
                self.phase("ERROR_RECOVERABLE", None);
                Err(error)
            }
        }
    }

    /// The compute role calls this before admission with its local execution
    /// mutex held. Administrative Control uses neither a GPU nor a Data slot.
    pub(crate) async fn reconcile_native_evaluation(&self) -> Result<Option<u64>> {
        let Some(outbox) = self.evaluation_outbox.as_ref() else {
            return Ok(None);
        };
        let read = outbox.clone();
        let retained = tokio::task::spawn_blocking(move || read.unsealed_evaluation())
            .await
            .map_err(|_| failure(ErrorCode::Unavailable, "Evaluation recovery reader stopped"))??;
        let Some((binding, recovery)) = retained else {
            return Ok(None);
        };
        let id = &binding.assignment_id;
        self.phase("RECONCILING_EVALUATION", Some(id.to_string()));
        self.lane_update(|state| state.generation = Some(binding.generation));
        let Some(recovery) = recovery else {
            self.lane_update(|state| {
                state.progress = Some(json!({"reason":"LEGACY_RECOVERY_CONTEXT_REQUIRED"}))
            });
            return Ok(Some(4_000));
        };
        if self.execution_fence.get().is_none() {
            return Err(failure(
                ErrorCode::Conflict,
                "Evaluation recovery requires an execution owner",
            ));
        }
        let signer = self.store.evaluation_signer()?;
        let authority = evaluation_authority(self.enrollment(), signer.digest())?;
        if signer.digest() != PublicIdentity::from_spki_b64(&self.link.coordinator_key)?.digest()
            || recovery.authority != authority
        {
            return Err(failure(
                ErrorCode::ForbiddenScope,
                "Evaluation recovery enrollment differs",
            ));
        }
        let manifest = recovery_manifest(
            &recovery,
            &binding,
            &signer,
            self.device().as_str(),
            self.remote.public_key().digest(),
        )?;
        let session = self.session()?;
        // /status authenticates the current session and binds it to the
        // assignment's registered device, including after a session change.
        let status = self
            .remote
            .get(&status_path(id, "status", &session), &self.stop)
            .await?;
        check_recovery_reply(&status, id, &manifest["evaluation_id"])?;
        let phase = status["status"].as_str();
        if phase == Some("LEASED") && session != recovery.original_session {
            return Ok(Some(2_000));
        }
        let release = phase == Some("LEASED");
        if !release {
            prove_terminal_unsealed(&status, &binding, &manifest, &signer, &session)?;
        }
        let settled = self
            .fenced(Workload::Evaluation, async {
                if self.session()? != session || self.snapshot().python_pid.is_some() {
                    return Err(failure(
                        ErrorCode::SessionSuperseded,
                        "Evaluation recovery owner changed",
                    ));
                }
                let outbox = outbox.clone();
                if release {
                    let read = outbox.clone();
                    let exact = binding.clone();
                    let unsealed = tokio::task::spawn_blocking(move || {
                        Ok::<_, kvalah_core::KvalahError>(
                            read.unsealed_evaluation()?
                                .is_some_and(|(retained, _)| retained == exact),
                        )
                    })
                    .await
                    .map_err(|_| {
                        failure(ErrorCode::Unavailable, "Evaluation journal reader stopped")
                    })??;
                    if unsealed && self.session()? == session {
                        // This is retirement of incomplete local work. Even an
                        // unmanaged Coordinator must not requeue this operation.
                        self.remote
                            .post(
                                &format!("{BASE}/{id}/release"),
                                json!({"session_id":session,"reason":"RECOVERY_UNSEALED"}),
                                &self.stop,
                            )
                            .await?;
                    }
                } else {
                    // Check the same binding and the absence of a seal again
                    // under the outbox lock before committing local retirement.
                    let exact = binding.clone();
                    tokio::task::spawn_blocking(move || {
                        outbox.cancel_evaluation_reservation(&exact)
                    })
                    .await
                    .map_err(|_| {
                        failure(ErrorCode::Unavailable, "Evaluation recovery writer stopped")
                    })??;
                }
                Ok(())
            })
            .await?;
        if settled.is_none() {
            self.lane_update(|state| {
                state.progress = Some(json!({"reason":"RESOURCE_QUIESCENCE_UNCONFIRMED"}))
            });
        }
        Ok(Some(1_000))
    }

    pub(crate) async fn drain_native_evaluation(&self) -> Result<bool> {
        let Some(outbox) = &self.evaluation_outbox else {
            return Ok(false);
        };
        if !self.remote.evaluation.load(Ordering::Acquire) || !self.snapshot().delivery_ready {
            return Ok(false);
        }
        let (_, pending) = self.read_evaluation_outbox(outbox).await?;
        let Some(entry) = pending else {
            return Ok(false);
        };
        let session = self.session()?;
        let job = entry.key.to_string();
        let stop = &self.native_evaluation_stop;
        let saved: Value =
            serde_json::from_slice(&outbox.record(entry.key)?).map_err(|_| invalid())?;
        self.phase(
            "UPLOADING",
            saved["task"]["task_id"].as_str().map(str::to_owned),
        );
        self.lane_update(|role| {
            role.generation = saved["assignment_binding"]["generation"].as_u64();
            role.progress = Some(json!({"bytes":entry.bytes,"status":"PENDING_ACK"}));
        });
        let _slot = self.transfer_slot(stop).await?;
        let buffer = (8 << 20) + 4 * entry.bytes.min(MIB);
        self.fenced(
            kvalah_scheduler::Workload::ModelTransfer,
            self.with_delivery_permit(
                &job,
                buffer,
                self.deliver_evaluation(outbox, &session, entry, stop),
            ),
        )
        .await?;
        self.phase("IDLE", None);
        Ok(true)
    }

    async fn native_evaluation(
        &self,
        lane: &NativeLane,
        job: &Assignment,
        id: &AssignmentId,
        session: &SessionId,
        recovery: EvaluationRecovery,
    ) -> Result<Option<OutboxEntry>> {
        let f = job.manifest();
        let outbox = self.evaluation_outbox.as_ref().ok_or_else(invalid)?;
        let reservation = evaluation_reservation(job, id)?;
        let started = Instant::now();
        let ack = self
            .remote
            .post(
                &format!("{BASE}/{id}/renew"),
                json!({"session_id":session,"phase":"DOWNLOADING","rows":0}),
                &self.native_evaluation_stop,
            )
            .await?;
        let expires = self.evaluation_expiry(&ack, f)?;
        let lease = Lease::new(self, session, expires);
        let (result, ()) = tokio::join!(
            async {
                let result = async {
                    let disk = self
                        .reserve_native_receipt(job, &lease, reservation.clone(), recovery)
                        .await?;
                    self.native_evaluation_work(lane, job, id, session, &lease, disk)
                        .await
                }
                .await;
                lease.stop.cancel();
                result
            },
            self.keep_evaluation(job, id, session, &lease),
        );
        if self.snapshot().python_pid.is_none()
            && let Some(permit) = lease.compute.lock().unwrap().take()
        {
            self.state
                .lock()
                .unwrap()
                .governor
                .release_quiesced(&permit);
        }
        let (measured, observations) = result?;
        self.phase("SAVING_RECEIPT", Some(id.to_string()));
        let record = native_record(
            job,
            measured,
            observations,
            started.elapsed(),
            self.remote.now(),
        )?;
        self.journal_evaluation(outbox, job, id, record, &reservation)
    }

    async fn reserve_native_receipt(
        &self,
        job: &Assignment,
        lease: &Lease,
        binding: EvaluationReservation,
        recovery: EvaluationRecovery,
    ) -> Result<u64> {
        self.phase("WAITING_DATA", Some(binding.assignment_id.to_string()));
        let _slot = self.transfer_slot(&lease.stop).await?;
        lease.remaining(self)?;
        let outbox = self.evaluation_outbox.as_ref().ok_or_else(invalid)?.clone();
        let required = field::<u64>(&job.manifest()["memory_requirements"]["disk_bytes"])?;
        let disk = self.store.evaluation_volume_available()?;
        if disk < required {
            return Err(failure(
                ErrorCode::DiskSpace,
                "Evaluation staging volume lacks signed headroom",
            ));
        }
        let now = self.remote.now();
        tokio::task::spawn_blocking(move || {
            outbox.reserve_recoverable_evaluation(&binding, &recovery, now)?;
            outbox.mark_evaluation_running(&binding)
        })
        .await
        .map_err(|_| {
            failure(
                ErrorCode::Unavailable,
                "Evaluation outbox reservation stopped",
            )
        })??;
        Ok(disk)
    }

    async fn keep_evaluation(
        &self,
        job: &Assignment,
        id: &AssignmentId,
        session: &SessionId,
        lease: &Lease,
    ) {
        while let Ok(remaining) = lease.remaining(self) {
            tokio::select! {
                _ = lease.stop.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis((remaining / 3).clamp(100, 8_000))) => {}
            }
            let mut progress = lease.progress.lock().unwrap().clone();
            progress["session_id"] = json!(session);
            let Ok(left) = lease.remaining(self) else {
                break;
            };
            let target = format!("{BASE}/{id}/renew");
            let Ok(renewed) = tokio::time::timeout(
                Duration::from_millis(left),
                self.remote.post(&target, progress, &lease.stop),
            )
            .await
            else {
                break;
            };
            match renewed {
                Ok(reply) => match self.evaluation_expiry(&reply, job.manifest()) {
                    Ok(expires) if lease.remaining(self).is_ok() => {
                        let duration =
                            Duration::from_millis(expires.saturating_sub(self.remote.now()));
                        let local = lease.compute.lock().unwrap();
                        if let Some(permit) = local.as_ref() {
                            let at = self.moment();
                            if !self.state.lock().unwrap().governor.renew_resources(
                                permit,
                                at,
                                at.monotonic_ms + duration.as_millis().min(120_000) as u64,
                            ) {
                                break;
                            }
                        }
                        *lease.expires.lock().unwrap() = (expires, Instant::now() + duration);
                        lease.reachable.store(true, Ordering::Release);
                    }
                    _ => break,
                },
                Err(error)
                    if matches!(
                        error.code.as_str(),
                        "UNAVAILABLE" | "RATE_LIMITED" | "CLOCK_SKEW"
                    ) =>
                {
                    lease.reachable.store(false, Ordering::Release);
                }
                Err(_) => break,
            }
        }
        lease.stop.cancel();
    }

    async fn native_evaluation_work(
        &self,
        lane: &NativeLane,
        job: &Assignment,
        id: &AssignmentId,
        session: &SessionId,
        lease: &Lease,
        disk: u64,
    ) -> Result<(Value, Observations)> {
        let scratch = kvalah_platform::private_tempdir()
            .map_err(|_| failure(ErrorCode::DiskSpace, "Cannot stage native evaluation"))?;
        let directory = scratch.path().join("holdout");
        tokio::fs::create_dir(&directory)
            .await
            .map_err(|_| failure(ErrorCode::DiskSpace, "Cannot create evaluation directory"))?;
        self.phase("STAGING", Some(id.to_string()));
        self.stage_evaluation(job, id, session, lease, &directory)
            .await?;
        let requirements = &job.manifest()["memory_requirements"];
        let sample = self.evaluation_sample(lane)?;
        sample.admit(
            &self.config.policy,
            field(&requirements["ram_bytes"])?,
            field(&requirements["vram_bytes"])?,
        )?;
        self.install_sensors(sample.sensors);
        let permit = {
            let mut current = lease.compute.lock().unwrap();
            lease.remaining(self)?;
            if !lease.reachable.load(Ordering::Acquire) {
                return Err(failure(
                    ErrorCode::Paused,
                    "Evaluation authority has not confirmed renewal",
                ));
            }
            let expires = lease.expires.lock().unwrap().0;
            let permit =
                self.reserve_evaluation(job.manifest(), id, expires, lane.model.max_context, disk)?;
            *current = Some(permit.clone());
            permit
        };
        self.phase("EVALUATING", Some(id.to_string()));
        lease.phase("LOADING_MODEL");
        self.lane_update(|role| {
            role.progress = Some(json!({"phase":"VERIFYING_RUNTIME","rows":0}))
        });
        let python = self
            .native_evaluation_supervisor(lane, scratch.path().to_path_buf())
            .await?;
        self.state.lock().unwrap().snapshot.evaluation_invocations += 1;
        let result = self
            .evaluate_with(&python, lane, job, lease, &permit, &directory)
            .await;
        self.finish_python(python).await?;
        result
    }

    async fn stage_evaluation(
        &self,
        job: &Assignment,
        id: &AssignmentId,
        session: &SessionId,
        lease: &Lease,
        directory: &std::path::Path,
    ) -> Result<()> {
        let f = job.manifest();
        for artifact in f["artifacts"].as_array().ok_or_else(invalid)? {
            let (slot, name) = evaluation_artifact(&artifact["kind"])?;
            let layout: StreamLayout = field(
                &json!({"sha256":artifact["sha256"],"bytes":artifact["bytes"],
                "chunk_bytes":artifact["chunk_bytes"],"parts":artifact["parts"]}),
            )?;
            let bytes = layout.bytes;
            let buffer = kvalah_storage::delivery::part_buffer_bytes(layout.chunk_bytes.min(bytes));
            let permit = {
                let mut local = lease.compute.lock().unwrap();
                let permit = self.staging_memory_permit(crate::execution::TrainingDemand {
                    job: id.as_str(),
                    backend: Backend::Mock,
                    model: None,
                    context: 0,
                    ram: buffer,
                    disk: 0,
                    traffic: 0,
                    remaining_ms: lease.remaining(self)?,
                })?;
                *local = Some(permit.clone());
                permit
            };
            let staged = async {
            let file = self
                .receive_artifact(
                    layout.clone(),
                    slot,
                    32 << 30,
                    &lease.stop,
                    || Ok(Duration::from_millis(lease.remaining(self)?)),
                    |part| status_path(id, &format!("parts/{}", part.sha256), session),
                )
                .await?;
            let disk = |_| {
                failure(
                    ErrorCode::DiskSpace,
                    "Cannot store approved evaluation part",
                )
            };
            let mut out = tokio::fs::File::create_new(directory.join(name))
                .await
                .map_err(disk)?;
            let mut file = tokio::fs::File::from_std(file).take(bytes + 1);
            let copied = tokio::select! {
                biased;
                _ = lease.stop.cancelled() => return Err(failure(ErrorCode::Stopped, "Evaluation staging cancelled")),
                result = tokio::io::copy(&mut file, &mut out) => result.map_err(disk)?,
            };
            if copied != bytes {
                return Err(failure(
                    ErrorCode::HashMismatch,
                    "Staged evaluation length changed",
                ));
            }
            out.flush().await.map_err(disk)?;
            out.sync_all().await.map_err(disk)?;
            self.retire_artifact(&layout, slot, 32 << 30).await;
            Ok::<(), crate::WorkerError>(())
            }.await;
            {
                let mut local = lease.compute.lock().unwrap();
                self.state
                    .lock()
                    .unwrap()
                    .governor
                    .release_quiesced(&permit);
                *local = None;
            }
            staged?;
        }
        Ok(())
    }

    async fn evaluate_with(
        &self,
        python: &Supervisor,
        lane: &NativeLane,
        job: &Assignment,
        lease: &Lease,
        permit: &ResourcePermit,
        directory: &std::path::Path,
    ) -> Result<(Value, Observations)> {
        let verification_started = Instant::now();
        let checked = self.checked_probe(python, &lease.stop).await?;
        let initial_verification = verification_started.elapsed().as_millis() as u64;
        let assigned = job.manifest();
        if checked.evidence != assigned["runtime_evidence"]
            || self
                .state
                .lock()
                .unwrap()
                .runtime
                .as_ref()
                .map(|r| &r.cuda_uuid)
                != Some(&checked.cuda_uuid)
        {
            return Err(failure(
                ErrorCode::RuntimeMismatch,
                "Loaded evaluator differs from the signed runtime",
            ));
        }
        let before_load = self.evaluation_sample(lane)?;
        let mem = &assigned["memory_requirements"];
        before_load.admit(
            &self.config.policy,
            field(&mem["ram_bytes"])?,
            field(&mem["vram_bytes"])?,
        )?;
        let mut sample = before_load;
        let mut refresh_sample = Instant::now();
        let mut request = python.begin_native_evaluation(directory, assigned)?;
        let mut output = Observations::new();
        output.verification_ms = initial_verification;
        self.account_evaluation_verification(initial_verification)?;
        let mut waiting = None;
        let mut next_permit = Instant::now();
        let mut sent_at = self.moment().monotonic_ms;
        let started = Instant::now();
        let mut timeline = Timeline::new();
        let mut publish = Instant::now();
        let mut waiting_since = None::<Instant>;
        loop {
            lease.remaining(self)?;
            if Instant::now() >= refresh_sample {
                sample = self.evaluation_sample(lane)?;
                sample.admit(&self.config.policy, 0, 0)?;
                self.install_sensors(sample.sensors.clone());
                refresh_sample = Instant::now() + Duration::from_millis(750);
            }
            let available = sample.sensors.ram_available_bytes.ok_or_else(invalid)?;
            if let Some(minimum) = output.minimum.last_mut() {
                *minimum = (*minimum).min(available);
            }
            for event in python
                .take_events()
                .into_iter()
                .filter(|e| e["id"] == request.id)
            {
                match event["type"].as_str() {
                    Some("permit_request") => {
                        waiting = Some(field(&event["step"])?);
                        waiting_since = Some(Instant::now());
                    }
                    Some("evaluation_sample") => {
                        output.start_sample(available, &event["residency"])?;
                        timeline.residency = if output.initial.len() == 1 {
                            "cold"
                        } else {
                            "warm"
                        };
                        timeline.pass = Value::Null;
                        timeline.enter("VERIFYING_MODEL");
                        lease.phase("LOADING_MODEL");
                    }
                    Some("evaluation_stage") => timeline.enter(match event["stage"].as_str() {
                        Some("verification_ms") => "VERIFYING_MODEL",
                        Some("placement_ms") if timeline.residency == "cold" => "PLACING_MODEL",
                        _ => return Err(invalid()),
                    }),
                    Some(kind @ ("evaluation_progress" | "loaded")) => {
                        let at = self.moment();
                        let elapsed = at.monotonic_ms.saturating_sub(sent_at);
                        let ms = if kind == "evaluation_progress" {
                            let rows = output.row(&event, assigned)?;
                            timeline.pass = event["pass"].clone();
                            timeline.enter("EVALUATING");
                            *lease.progress.lock().unwrap() =
                                json!({"phase":"EVALUATING","rows":rows,"pass":event["pass"]});
                            bounded_compute(&event["compute_ms"], elapsed)?
                        } else {
                            timeline.enter("EVALUATING");
                            let verification = duration_ms(&event["verification_ms"])?;
                            output.verification_ms += verification;
                            self.account_evaluation_verification(verification)?;
                            let placement = bounded_compute(&event["placement_ms"], elapsed)?;
                            if timeline.residency == "warm" && placement != 0 {
                                return Err(invalid());
                            }
                            output.placement_ms += placement;
                            placement
                        };
                        if ms == 0 {
                            continue;
                        }
                        output.gpu_operation_ms += ms;
                        let ledger = {
                            let mut state = self.state.lock().unwrap();
                            state.governor.account(at, ms, ms, 0, 0, None);
                            let rest = state.governor.after_step(ms, sent_at, at)?;
                            if !rest.is_finite() {
                                return Err(failure(
                                    ErrorCode::Paused,
                                    "Governor paused Evaluation",
                                ));
                            }
                            next_permit =
                                Instant::now() + Duration::from_millis(rest.ceil() as u64);
                            if rest > 0.0 && output.governor_events.len() < 128 {
                                output
                                    .governor_events
                                    .push(json!({"at_ms":started.elapsed().as_secs_f64()*1000.0,
                                    "kind":"throttled","reason":"gpu_duty_cycle"}));
                            }
                            state.governor.ledger().clone()
                        };
                        self.store.save_ledger(&ledger)?;
                    }
                    _ => {}
                }
            }
            if let Some(reply) = request.try_reply() {
                return Ok((reply?, output));
            }
            if waiting.is_some()
                && Instant::now() >= next_permit
                && lease.reachable.load(Ordering::Acquire)
            {
                // The model is still resident. Re-read reserve and pressure
                // without charging model placement again.
                sample = self.evaluation_sample(lane)?;
                sample.admit(&self.config.policy, 0, 0)?;
                self.install_sensors(sample.sensors.clone());
                refresh_sample = Instant::now() + Duration::from_millis(750);
            }
            let at = self.moment();
            {
                let mut state = self.state.lock().unwrap();
                if !state.governor.resource_active(permit, at) {
                    return Err(failure(
                        ErrorCode::Paused,
                        "Local Governor withdrew Evaluation permit",
                    ));
                }
            }
            if let Some(step) = waiting.take_if(|_| {
                Instant::now() >= next_permit && lease.reachable.load(Ordering::Acquire)
            }) {
                lease.remaining(self)?;
                if let Some(waiting_since) = waiting_since.take() {
                    output.duty_wait_ms += next_permit
                        .saturating_duration_since(waiting_since)
                        .as_millis() as u64;
                }
                request.permit_step(step)?;
                sent_at = at.monotonic_ms;
            }
            let wait = next_permit
                .saturating_duration_since(Instant::now())
                .as_nanos()
                .div_ceil(1_000_000) as u64;
            let window = kvalah_scheduler::step_window(
                waiting.is_some(),
                lease.reachable.load(Ordering::Acquire),
                wait,
                lease.remaining(self)?,
            );
            if Instant::now() >= publish {
                let remaining = lease.remaining(self)?;
                self.lane_update(|role| {
                    role.progress =
                        Some(timeline.snapshot(lease, output.rows, remaining, wait, waiting))
                });
                publish = Instant::now() + Duration::from_millis(250);
            }
            tokio::select! {
                _ = lease.stop.cancelled() => {},
                _ = tokio::time::sleep(Duration::from_millis(window.next_check_ms)) => {},
            }
        }
    }

    fn account_evaluation_verification(&self, ms: u64) -> Result<()> {
        let at = self.moment();
        let ledger = {
            let mut state = self.state.lock().unwrap();
            state.governor.account(at, ms, 0, ms, 0, None);
            state.governor.ledger().clone()
        };
        self.store.save_ledger(&ledger)?;
        Ok(())
    }
}

fn bounded_compute(event: &Value, elapsed: u64) -> Result<u64> {
    Ok(duration_ms(event)?.min(elapsed))
}

fn duration_ms(event: &Value) -> Result<u64> {
    Ok(event
        .as_f64()
        .filter(|n| n.is_finite() && (0.0..=7_200_000.0).contains(n))
        .ok_or_else(invalid)?
        .ceil() as u64)
}

fn terminal_unsealed(status: &Value, id: &AssignmentId, evaluation_id: &Value) -> bool {
    matches!(
        status["status"].as_str(),
        Some("CANCELLED" | "EXPIRED" | "RELEASED")
    ) && check_recovery_reply(status, id, evaluation_id).is_ok()
}

fn check_recovery_reply(status: &Value, id: &AssignmentId, evaluation_id: &Value) -> Result<()> {
    if status["assignment_id"].as_str() != Some(id.as_str())
        || !evaluation_id.is_string()
        || &status["evaluation_id"] != evaluation_id
        || !status.get("receipt_sha256").is_some_and(Value::is_null)
    {
        return Err(failure(
            ErrorCode::ForbiddenScope,
            "Evaluation recovery status differs",
        ));
    }
    Ok(())
}

fn recovery_manifest(
    recovery: &EvaluationRecovery,
    binding: &EvaluationReservation,
    signer: &PublicIdentity,
    device: &str,
    worker_key: Sha256Digest,
) -> Result<Value> {
    let proof = verify_envelope(&canonical(&recovery.assignment)?, signer)?;
    let payload = proof.canonical_payload();
    let manifest: Value = serde_json::from_slice(payload).map_err(|_| invalid())?;
    if recovery.version != 1
        || proof.kind() != &EnvelopeKind::Manifest
        || manifest["kind"] != "evaluation-only"
        || manifest["device_id"] != device
        || PublicIdentity::from_spki_b64(
            manifest["worker_signing_key"]
                .as_str()
                .ok_or_else(invalid)?,
        )?
        .digest()
            != worker_key
        || manifest["assignment_id"] != binding.assignment_id.as_str()
        || manifest["lease_expires_at"].as_u64() != Some(binding.generation)
        || manifest["expiration"].as_u64() != Some(binding.expires_at)
        || sha256(payload) != binding.assignment_sha256
    {
        return Err(failure(
            ErrorCode::ForbiddenScope,
            "Evaluation recovery assignment differs",
        ));
    }
    Ok(manifest)
}

fn prove_terminal_unsealed(
    status: &Value,
    binding: &EvaluationReservation,
    manifest: &Value,
    signer: &PublicIdentity,
    session: &SessionId,
) -> Result<()> {
    let id = &binding.assignment_id;
    let evaluation = &manifest["evaluation_id"];
    check_recovery_reply(status, id, evaluation)?;
    match status["status"].as_str() {
        Some("RESTART_REQUIRED") => verify_restart(
            status,
            &json!({"assignment_binding":{"sha256":binding.assignment_sha256,"generation":binding.generation}}),
            manifest,
            signer,
            session,
        ),
        _ if terminal_unsealed(status, id, evaluation) => Ok(()),
        _ => Err(failure(
            ErrorCode::Conflict,
            "Evaluation recovery outcome is unconfirmed",
        )),
    }
}

fn native_record(
    job: &Assignment,
    measured: Value,
    samples: Observations,
    wall: Duration,
    now: u64,
) -> Result<Value> {
    let f = job.manifest();
    let keys = [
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
    ];
    let mut record = Value::Object(
        keys.into_iter()
            .filter_map(|k| f.get(k).map(|v| (k.into(), v.clone())))
            .collect(),
    );
    record["split"] = json!(job.split());
    record["phase_timing"] = samples.timing();
    if f["operation"] == "preflight" {
        let rows = measured["samples"]
            .as_array()
            .filter(|v| v.len() == 2 && samples.initial.len() == 2)
            .ok_or_else(invalid)?;
        let mut evidence = Vec::with_capacity(2);
        for (i, row) in rows.iter().enumerate() {
            evidence.push(json!({"residency":row["residency"],"allocator_peak_bytes":row["allocator_peak_bytes"],
                "process_peak_bytes":row["process_peak_bytes"],"process_baseline_bytes":row["process_baseline_bytes"],
                "system_available_start_bytes":samples.initial[i],"system_available_min_bytes":samples.minimum[i],
                "memory_pressure":"normal"}));
        }
        record["version"] = json!(1);
        record["method"] = json!("fusion-evaluation-cold-warm-v1");
        record["profile"] = f["memory_profile"].clone();
        record["recorded_at"] = json!(now);
        record["expires_at"] = json!(now + 7 * 86_400_000 - 1000);
        record["samples"] = json!(evidence);
    } else {
        for k in [
            "passes",
            "model_load_ms",
            "allocator_peak_bytes",
            "process_peak_bytes",
        ] {
            record[k] = measured[k].clone();
        }
        record["status"] = json!("COMPLETE");
        record["runtime"] = f["runtime_evidence"]["runtime"].clone();
        record["wall_ms"] = json!(wall.as_secs_f64() * 1000.0);
        record["memory_pressure"] = json!("normal");
        record["governor_events"] = json!(samples.governor_events);
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_requires_signed_exact_generation_and_current_session_for_restart() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};
        let key = SigningKey::from_bytes(&[17; 32]);
        let public = STANDARD.encode(key.verifying_key().to_public_key_der().unwrap().as_bytes());
        let signer = PublicIdentity::from_spki_b64(&public).unwrap();
        let id = "b72fcc38-f514-4236-bc09-319acb45c91b"
            .parse::<AssignmentId>()
            .unwrap();
        let original_session = "ses-original".parse::<SessionId>().unwrap();
        let current = "ses-resumed".parse::<SessionId>().unwrap();
        let job = json!({
            "format":"kvalah-expert-fusion/v1","kind":"evaluation-only",
            "assignment_id":id,"evaluation_id":"cfa08ae8-b80b-436f-a928-4fd279f77706",
            "device_id":"dev-evidence","lease_expires_at":10,"expiration":1000,
            "worker_signing_key":public
        });
        let sign = |manifest: &Value| {
            json!({"manifest":manifest,"signature":STANDARD.encode(
                key.sign(&canonical(manifest).unwrap()).to_bytes())})
        };
        let binding = EvaluationReservation {
            assignment_id: id,
            assignment_sha256: sha256(&canonical(&job).unwrap()),
            generation: 10,
            expires_at: 1000,
        };
        let mut recovery = EvaluationRecovery {
            version: 1,
            assignment: sign(&job),
            authority: signer.digest(),
            original_session,
        };
        let manifest = recovery_manifest(
            &recovery,
            &binding,
            &signer,
            "dev-evidence",
            signer.digest(),
        )
        .unwrap();
        let mut retirement = json!({
            "format":"kvalah-expert-fusion/v1","kind":"evaluation-retirement/v1",
            "status":"RESTART_REQUIRED","device_id":job["device_id"],"assignment_id":job["assignment_id"],
            "evaluation_id":job["evaluation_id"],"session_id":current,"control_revision":2,
            "assignment_sha256":binding.assignment_sha256,"assignment_generation":binding.generation,
        });
        let status = |signed: Value| {
            json!({
                "status":"RESTART_REQUIRED","assignment_id":binding.assignment_id,
                "evaluation_id":job["evaluation_id"],"receipt_sha256":null,"retirement":signed
            })
        };
        assert!(
            prove_terminal_unsealed(
                &status(sign(&retirement)),
                &binding,
                &manifest,
                &signer,
                &current
            )
            .is_ok()
        );
        assert!(
            prove_terminal_unsealed(
                &status(sign(&retirement)),
                &binding,
                &manifest,
                &signer,
                &recovery.original_session
            )
            .is_err()
        );
        let mut forged = sign(&retirement);
        forged["signature"] = json!(STANDARD.encode([7u8; 64]));
        assert!(
            prove_terminal_unsealed(&status(forged), &binding, &manifest, &signer, &current)
                .is_err()
        );
        retirement["assignment_generation"] = json!(11);
        assert!(
            prove_terminal_unsealed(
                &status(sign(&retirement)),
                &binding,
                &manifest,
                &signer,
                &current
            )
            .is_err()
        );
        recovery.assignment["manifest"]["device_id"] = json!("dev-different");
        assert!(
            recovery_manifest(
                &recovery,
                &binding,
                &signer,
                "dev-evidence",
                signer.digest()
            )
            .is_err()
        );
    }

    #[test]
    fn only_an_exact_terminal_assignment_without_receipt_retires_its_reservation() {
        let id: AssignmentId = "d572ecd1-9979-468a-8a11-3df51af2533d".parse().unwrap();
        let evaluation = json!("d96da006-34d5-4807-afdc-f63deed4e84e");
        let status = json!({
            "assignment_id":id, "evaluation_id":evaluation,
            "receipt_sha256":null, "status":"CANCELLED"
        });
        assert!(terminal_unsealed(&status, &id, &evaluation));
        for (field, replacement) in [
            ("assignment_id", json!("unrelated")),
            ("evaluation_id", json!("unrelated")),
            ("receipt_sha256", json!("retained")),
            ("status", json!("LEASED")),
            ("status", json!("COMPLETE")),
            ("status", json!("RESTART_REQUIRED")),
        ] {
            let mut wrong = status.clone();
            wrong[field] = replacement;
            assert!(!terminal_unsealed(&wrong, &id, &evaluation));
        }
        let mut status = status;
        status["status"] = json!("EXPIRED");
        assert!(terminal_unsealed(&status, &id, &evaluation));
        status.as_object_mut().unwrap().remove("receipt_sha256");
        assert!(!terminal_unsealed(&status, &id, &evaluation));
    }

    #[test]
    fn calibration_rows_advance_across_the_cold_warm_reset() {
        let plan = json!({"operation":"preflight","evaluation_mode":"paired","expected_rows":372});
        let mut trace = Observations::new();
        for (index, residency) in ["cold", "warm"].into_iter().enumerate() {
            trace.start_sample(10, &json!(residency)).unwrap();
            assert!(trace.row(&json!({"pass":"bare","rows":1}), &plan).is_err());
            assert_eq!(
                trace
                    .row(&json!({"pass":"candidate","rows":1}), &plan)
                    .unwrap(),
                (2 * index + 1) as u64
            );
            assert!(
                trace
                    .row(&json!({"pass":"candidate","rows":1}), &plan)
                    .is_err()
            );
            assert_eq!(
                trace.row(&json!({"pass":"bare","rows":2}), &plan).unwrap(),
                (2 * index + 2) as u64
            );
        }
        assert!(trace.start_sample(10, &json!("warm")).is_err());
        assert_eq!(duration_ms(&json!(1000.5)).unwrap(), 1001);
        assert_eq!(bounded_compute(&json!(0), 15_000).unwrap(), 0);
        assert_eq!(bounded_compute(&json!(75.2), 30).unwrap(), 30);
    }
}
