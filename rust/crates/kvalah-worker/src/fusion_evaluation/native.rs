use super::*;
use crate::{EvaluationSample, Phase};
use kvalah_fusion::evaluation::verify_calibration;
use kvalah_python::{NativeEvaluation, Supervisor};
use kvalah_storage::EvaluationReservation;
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
        if claims["runtime_evidence"] != runtime.evidence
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
}

impl Observations {
    fn new() -> Self {
        Self {
            initial: Vec::new(),
            minimum: Vec::new(),
            governor_events: Vec::new(),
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
                .map(|runtime| runtime.evidence["fingerprint"].clone())
        };
        let Some(fingerprint) = present else {
            return Ok(Vec::new());
        };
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
        let now = self.remote.now();
        tokio::task::spawn_blocking(move || {
            let reserved = outbox.recover_evaluation(now)?;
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
        self.phase("PREPARING", Some(id.to_string()));
        self.lane_update(|role| role.generation = job.manifest()["lease_expires_at"].as_u64());
        let result = self.native_evaluation(lane, &job, &id, &session).await;
        match result {
            Ok(_) => {
                self.phase("IDLE", None);
                Ok(250)
            }
            Err(error) => {
                let binding = evaluation_reservation(&job, &id)?;
                // A recoverable local publication error does not relinquish
                // a completed assignment. Delivery rechecks live authority.
                if !matches!(error.code(), "LEASE_EXPIRED" | "STALE")
                    && matches!(outbox.has_ready_evaluation(&binding), Ok(false))
                {
                    let reason = if error.code() == "PAUSED" {
                        "WORKER_STOPPED"
                    } else {
                        error.code()
                    };
                    let released = self
                        .remote
                        .post(
                            &format!("{BASE}/{id}/release"),
                            json!({"session_id":session,"reason":reason}),
                            &self.stop,
                        )
                        .await;
                    if let Ok(reply) = released
                        && matches!(
                            reply["status"].as_str(),
                            Some("QUEUED" | "FAILED" | "RESTART_REQUIRED")
                        )
                        && self.session().is_ok_and(|active| active == session)
                        && self.snapshot().python_pid.is_none()
                    {
                        outbox.cancel_evaluation_reservation(&binding)?;
                    }
                }
                self.phase("ERROR_RECOVERABLE", None);
                Err(error)
            }
        }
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
        let permit = {
            // Stage on the same disk/transport schedule as signed downloads.
            // The original lease bounds waiting for the FIFO slot.
            let remaining = Duration::from_millis(lease.remaining(self)?);
            let _slot = tokio::time::timeout(remaining, self.transfer_slot(&lease.stop))
                .await
                .map_err(|_| {
                    failure(
                        ErrorCode::LeaseExpired,
                        "Evaluation expired while waiting for disk admission",
                    )
                })??;
            let sample = self.evaluation_sample(lane)?;
            let requirements = &f["memory_requirements"];
            sample.admit(
                &self.config.policy,
                field(&requirements["ram_bytes"])?,
                field(&requirements["vram_bytes"])?,
            )?;
            self.install_sensors(sample.sensors);
            lease.remaining(self)?;
            let disk = self.store.evaluation_volume_available()?;
            let permit = self.reserve_evaluation(f, id, expires, lane.model.max_context, disk)?;
            let reserved = tokio::task::spawn_blocking({
                let outbox = outbox.clone();
                let binding = reservation.clone();
                let now = self.remote.now();
                move || {
                    outbox.reserve_evaluation(&binding, now)?;
                    outbox.mark_evaluation_running(&binding)
                }
            })
            .await
            .map_err(|_| {
                failure(
                    ErrorCode::Unavailable,
                    "Evaluation outbox reservation stopped",
                )
            })
            .and_then(|result| result.map_err(Into::into));
            if let Err(error) = reserved {
                self.state
                    .lock()
                    .unwrap()
                    .governor
                    .release_quiesced(&permit);
                return Err(error);
            }
            permit
        };
        let (result, ()) = tokio::join!(
            async {
                let result = self
                    .native_evaluation_work(lane, job, id, session, &lease, &permit)
                    .await;
                lease.stop.cancel();
                result
            },
            self.keep_evaluation(job, id, session, &lease),
        );
        if self.snapshot().python_pid.is_none() {
            self.state
                .lock()
                .unwrap()
                .governor
                .release_quiesced(&permit);
        }
        let (measured, observations) = result?;
        let record = native_record(
            job,
            measured,
            observations,
            started.elapsed(),
            self.remote.now(),
        )?;
        self.journal_evaluation(outbox, job, id, record, &reservation)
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
            self.lane_update(|role| role.progress = Some(progress.clone()));
            progress["session_id"] = json!(session);
            let renewed = self
                .remote
                .post(&format!("{BASE}/{id}/renew"), progress, &lease.stop)
                .await;
            match renewed {
                Ok(reply) => match self.evaluation_expiry(&reply, job.manifest()) {
                    Ok(expires) => {
                        let duration =
                            Duration::from_millis(expires.saturating_sub(self.remote.now()));
                        *lease.expires.lock().unwrap() = (expires, Instant::now() + duration);
                        lease.reachable.store(true, Ordering::Release);
                    }
                    Err(_) => break,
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
        permit: &ResourcePermit,
    ) -> Result<(Value, Observations)> {
        let scratch = kvalah_platform::private_tempdir()
            .map_err(|_| failure(ErrorCode::DiskSpace, "Cannot stage native evaluation"))?;
        let directory = scratch.path().join("holdout");
        tokio::fs::create_dir(&directory)
            .await
            .map_err(|_| failure(ErrorCode::DiskSpace, "Cannot create evaluation directory"))?;
        self.stage_evaluation(job, id, session, lease, &directory)
            .await?;
        lease.remaining(self)?;
        self.phase("EVALUATING", Some(id.to_string()));
        lease.phase("LOADING_MODEL");
        let python = self
            .native_evaluation_supervisor(lane, scratch.path().to_path_buf())
            .await?;
        self.state.lock().unwrap().snapshot.evaluation_invocations += 1;
        let result = self
            .evaluate_with(&python, lane, job, lease, permit, &directory)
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
            let _slot = self.transfer_slot(&lease.stop).await?;
            lease.remaining(self)?;

            let (slot, name) = evaluation_artifact(&artifact["kind"])?;
            let layout: StreamLayout = field(
                &json!({"sha256":artifact["sha256"],"bytes":artifact["bytes"],
                "chunk_bytes":artifact["chunk_bytes"],"parts":artifact["parts"]}),
            )?;
            let bytes = layout.bytes;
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
        let checked = self.checked_probe(python, &lease.stop).await?;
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
        let mut waiting = None;
        let mut next_permit = Instant::now();
        let mut sent_at = self.moment().monotonic_ms;
        let started = Instant::now();
        loop {
            let remaining = lease.remaining(self)?;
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
                    Some("permit_request") => waiting = Some(field(&event["step"])?),
                    Some("evaluation_sample") => {
                        output.start_sample(available, &event["residency"])?
                    }
                    Some(kind @ ("evaluation_progress" | "loaded")) => {
                        if kind == "evaluation_progress" && assigned["operation"] == "evaluate" {
                            *lease.progress.lock().unwrap() = json!({"phase":"EVALUATING","rows":event["rows"],"pass":event["pass"]});
                        }
                        let at = self.moment();
                        let elapsed = at.monotonic_ms.saturating_sub(sent_at);
                        let ms = if kind == "evaluation_progress" {
                            bounded_compute(&event["compute_ms"], elapsed)?
                        } else {
                            elapsed
                        };
                        let ledger = {
                            let mut state = self.state.lock().unwrap();
                            state.governor.account(at, elapsed, ms, 0, 0, None);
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
            let at = self.moment();
            {
                let mut state = self.state.lock().unwrap();
                if !state
                    .governor
                    .renew_resources(permit, at, at.monotonic_ms + remaining)
                    || !state.governor.resource_active(permit, at)
                {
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
                request.permit_step(step)?;
                sent_at = at.monotonic_ms;
            }
            tokio::select! {
                _ = lease.stop.cancelled() => {},
                _ = tokio::time::sleep(Duration::from_millis(20)) => {},
            }
        }
    }
}

fn bounded_compute(event: &Value, elapsed: u64) -> Result<u64> {
    Ok((event
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.)
        .ok_or_else(invalid)?
        .ceil() as u64)
        .min(elapsed))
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
