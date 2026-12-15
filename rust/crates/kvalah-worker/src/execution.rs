use crate::{
    FaultPoint, Result, Runtime, WORK_LANE, WorkLane, Worker, failure, sample_latency, task::Task,
    wire::wall_ms,
};
use kvalah_core::{ErrorCode, RuntimeFingerprint, Sha256Digest, Timestamp};
use kvalah_governor::{Demand, PermitRequest, Phase, ResourcePermit, Resources};
use kvalah_protocol::dto::Backend;
use kvalah_python::{Config as PythonConfig, Request, Supervisor, identity};
use kvalah_scheduler::{DeviceSnapshot, MemoryPressure, Requirement, Workload};
use kvalah_transport::CancellationToken;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Mutex as AsyncMutex;

const PAUSE_POLL: Duration = Duration::from_millis(40);
const PREPARE: u8 = 0;
const COMPUTE: u8 = 1;
const UPLOAD: u8 = 2;
const RESULT_RESERVE: u64 = 128 * 1024;

struct LaneRetry {
    due: tokio::time::Instant,
    failures: u32,
}

impl LaneRetry {
    fn new() -> Self {
        Self {
            due: tokio::time::Instant::now(),
            failures: 0,
        }
    }

    fn record(&mut self, worker: &Worker, result: Result<u64>) {
        let delay = match result {
            Ok(delay) => {
                self.failures = 0;
                worker.lane_update(|lane| {
                    lane.last_error = None;
                    lane.retry_at_ms = None;
                });
                delay
            }
            Err(error) => {
                worker.note_error(&error);
                let delay = 250 << self.failures.min(5);
                self.failures = self.failures.saturating_add(1);
                worker.lane_update(|lane| lane.retry_at_ms = Some(wall_ms().saturating_add(delay)));
                delay
            }
        };
        self.due = tokio::time::Instant::now() + Duration::from_millis(delay.clamp(250, 30_000));
    }
}

async fn readiness_reply(mut request: Request, stop: &CancellationToken) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if stop.is_cancelled() || Instant::now() >= deadline {
            let _ = tokio::task::spawn_blocking(move || request.cancel()).await;
            return Err(failure(
                ErrorCode::RuntimeRequired,
                "runtime readiness check timed out or was cancelled",
            ));
        }
        if let Some(response) = request.try_reply() {
            return Ok(response?);
        }
        tokio::select! {
            _ = stop.cancelled() => {}
            _ = tokio::time::sleep(PAUSE_POLL) => {}
        }
    }
}

pub(super) struct TrainingDemand<'a> {
    pub job: &'a str,
    pub backend: Backend,
    pub model: Option<Sha256Digest>,
    pub context: u16,
    pub ram: u64,
    pub disk: u64,
    pub traffic: u64,
    pub remaining_ms: u64,
}

#[derive(Clone, Copy)]
struct Deadline {
    server_ms: u64,
    until: Instant,
}

pub(crate) struct Lease {
    deadline: Mutex<Deadline>,
    round_end: u64,
    phase: AtomicU8,
    pub stop: CancellationToken,
}

impl Lease {
    pub fn new(task: &Task, worker: &Worker) -> Self {
        let server_ms = task.manifest.lease_expires_at.get();
        Self {
            deadline: Mutex::new(Deadline {
                server_ms,
                until: Instant::now()
                    + Duration::from_millis(
                        server_ms.saturating_sub(worker.remote.now()).min(1_350_000),
                    ),
            }),
            round_end: task.manifest.round_deadline_at.get(),
            phase: AtomicU8::new(PREPARE),
            stop: worker.stop.child_token(),
        }
    }

    fn remaining(&self, worker: &Worker) -> u64 {
        let deadline = *self.deadline.lock().unwrap();
        deadline.server_ms.saturating_sub(worker.remote.now()).min(
            deadline
                .until
                .saturating_duration_since(Instant::now())
                .as_millis() as u64,
        )
    }

    pub fn check(&self, worker: &Worker) -> Result<()> {
        if self.stop.is_cancelled() || self.remaining(worker) == 0 {
            Err(failure(
                ErrorCode::LeaseExpired,
                "the assignment lease is unavailable",
            ))
        } else {
            Ok(())
        }
    }

    pub fn uploading(&self) {
        self.phase.store(UPLOAD, Ordering::Release);
    }

    fn phase_name(phase: u8) -> &'static str {
        match phase {
            COMPUTE => "compute",
            UPLOAD => "upload",
            _ => "prepare",
        }
    }
}

/// Only the checked Sidecar probe may supply the precision for native MLX.
/// It is a calibration key component, not a Coordinator default.
fn mlx_training_precision(probe: &Value) -> Result<String> {
    let device = probe["device"].as_str().unwrap_or_default();
    if probe["metal_available"] != true
        || device
            .strip_prefix("Device(gpu, ")
            .and_then(|s| s.strip_suffix(')'))
            .is_none_or(|index| index.parse::<u32>().is_err())
        || probe["precision"] != "mlx-mixed+fp32-B"
    {
        return Err(failure(
            ErrorCode::RuntimeMismatch,
            "MLX training requires a verified Metal GPU and a supported precision",
        ));
    }
    Ok(probe["precision"].as_str().unwrap().to_owned())
}

#[test]
fn verified_mlx_training_identity_requires_gpu_and_exact_precision() {
    let valid =
        json!({"device":"Device(gpu, 0)","metal_available":true,"precision":"mlx-mixed+fp32-B"});
    assert_eq!(mlx_training_precision(&valid).unwrap(), "mlx-mixed+fp32-B");
    for (key, bad) in [
        ("device", json!("Device(cpu, 0)")),
        ("device", json!("not gpu")),
        ("precision", Value::Null),
        ("precision", json!("fp32")),
        ("metal_available", json!(false)),
    ] {
        let mut probe = valid.clone();
        probe[key] = bad;
        assert!(mlx_training_precision(&probe).is_err());
    }
}

// At most one independent acknowledgement read while a long idle
// claim is backed off. A failed status read never shortens that backoff.
fn ack_window(lane: WorkLane, result: &Result<u64>) -> Option<Duration> {
    (matches!(lane, WorkLane::Compute) && matches!(result, Ok(10_000..)))
        .then_some(Duration::from_secs(5))
}

#[cfg(test)]
#[test]
fn idle_claim_ack_window_is_bounded_to_long_compute_sleeps() {
    assert_eq!(
        ack_window(WorkLane::Compute, &Ok(30000)),
        Some(Duration::from_secs(5))
    );
    for n in [250, 500, 5000, 9999] {
        assert_eq!(ack_window(WorkLane::Compute, &Ok(n)), None);
    }
    for lane in [WorkLane::Storage, WorkLane::Delivery] {
        assert_eq!(ack_window(lane, &Ok(30000)), None);
    }
    assert_eq!(
        ack_window(
            WorkLane::Compute,
            &Err(failure(ErrorCode::Stopped, "cancel"))
        ),
        None
    );
}

impl Worker {
    pub(crate) async fn run_work(self: &Arc<Self>) -> Result<()> {
        let python = Arc::new(AsyncMutex::new(()));
        let mut roles = tokio::task::JoinSet::new();
        for lane in [WorkLane::Storage, WorkLane::Delivery, WorkLane::Compute] {
            let worker = self.clone();
            let python = python.clone();
            roles.spawn(async move {
                WORK_LANE
                    .scope(lane, worker.dispatch_role(lane, &python))
                    .await;
            });
        }
        if !self.config.python.as_os_str().is_empty()
            && (self.config.fusion_model.is_none() || self.training.is_some())
            && (self.config.evaluation_model.is_none() || self.evaluation.is_some())
        {
            let worker = self.clone();
            roles.spawn(async move {
                WORK_LANE
                    .scope(WorkLane::Compute, worker.run_runtime_probe(&python))
                    .await;
            });
        }
        let mut panicked = false;
        while let Some(result) = roles.join_next().await {
            if result.is_err() {
                panicked = true;
                self.stop();
            }
        }
        if panicked {
            return Err(failure(
                ErrorCode::Internal,
                "Worker role terminated without quiescing",
            ));
        }
        Ok(())
    }

    async fn dispatch_role(&self, lane: WorkLane, python: &AsyncMutex<()>) {
        let mut retry = LaneRetry::new();
        while !self.stop.is_cancelled() {
            let result = match lane {
                WorkLane::Storage if self.snapshot().storage_ready => self
                    .admitted_work(true)
                    .await
                    .map(|next| next.unwrap_or(1_000)),
                WorkLane::Delivery => self.drain_results().await,
                WorkLane::Compute => {
                    if let Ok(_python) = python.try_lock() {
                        match Box::pin(self.reconcile_native_evaluation()).await {
                            Ok(Some(delay)) => Ok(delay),
                            Ok(None) if self.snapshot().ready => self
                                .admitted_work(false)
                                .await
                                .map(|next| next.unwrap_or(1_000)),
                            Ok(None) => Ok(500),
                            Err(error) => Err(error),
                        }
                    } else {
                        Ok(500)
                    }
                }
                WorkLane::Storage => Ok(1_000),
            };
            let check = ack_window(lane, &result).and_then(|delay| {
                self.state
                    .lock()
                    .unwrap()
                    .pending_round_ack
                    .take()
                    .map(|key| (delay, key))
            });
            retry.record(self, result);
            if let Some((delay, key)) = check {
                // No Python guard or execution permit survives into this wait.
                // Keep a single writer on the compute lane. The next normal
                // reconcile recovers the durable entry even if this read fails.
                tokio::select! {
                    _ = self.stop.cancelled() => return,
                    _ = tokio::time::sleep(delay) => {}
                }
                if !self.stop.is_cancelled() && self.snapshot().connected {
                    tokio::select! {
                        _ = self.stop.cancelled()=>return,
                        _ = tokio::time::sleep_until(retry.due)=>{},
                        result=self.refresh_round_ack(key)=>if let Err(e)=result {self.note_error(&e);},
                    }
                }
            }
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = tokio::time::sleep_until(retry.due) => {}
            }
        }
    }

    async fn drain_results(&self) -> Result<u64> {
        let worked = if self.evaluation_outbox.is_some() {
            self.drain_native_evaluation().await?
        } else {
            self.drain_fusion().await?
        };
        if !worked {
            self.phase("IDLE", None);
        }
        Ok(if worked { 250 } else { 1_000 })
    }

    pub(super) async fn transfer_slot(
        &self,
        cancel: &CancellationToken,
    ) -> Result<tokio::sync::SemaphorePermit<'_>> {
        // One FIFO slot bounds in-flight Data from this profile. Control uses
        // its own channel and no role holds the slot across retry backoff.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(failure(ErrorCode::Stopped, "data role was cancelled")),
            permit = self.data_slot.acquire() => permit.map_err(|_| failure(ErrorCode::Stopped, "data slot closed")),
        }
    }

    async fn run_runtime_probe(&self, python: &AsyncMutex<()>) {
        while !self.stop.is_cancelled() {
            let mut delay = Duration::from_secs(1);
            if let Ok(_python) = python.try_lock() {
                let refresh = {
                    let state = self.state.lock().unwrap();
                    state.snapshot.connected
                        && (self.evaluation.is_none()
                            || !self.native_evaluation_stop.is_cancelled())
                        && state.snapshot.python_pid.is_none()
                        && !state.runtime_fresh(wall_ms())
                };
                if refresh
                    && let Err(error) = if self.evaluation.is_some() || self.native_plan().is_some()
                    {
                        self.fenced(Workload::RuntimeProbe, self.admitted_probe())
                            .await
                    } else {
                        self.fenced(Workload::ModelLoading, self.probe(&self.stop))
                            .await
                    }
                {
                    self.probe_error(&error);
                    delay = Duration::from_secs(5);
                }
            }
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    async fn admitted_work(&self, storage: bool) -> Result<Option<u64>> {
        if storage {
            return self.work_storage().await;
        }
        let workload = if self.evaluation.is_some() {
            Workload::Evaluation
        } else {
            Workload::Training
        };
        if self.execution_fence.get().is_some() {
            let mut state = self.state.lock().unwrap();
            if self
                .checked_context(state.snapshot.runtime.as_ref())
                .is_none()
            {
                return Err(failure(
                    ErrorCode::RuntimeMismatch,
                    "Runtime changed after Desktop preflight",
                ));
            }
            if !state
                .governor
                .decide(self.moment(), Phase::Admission, false, None)
                .run
            {
                self.lane_update_with(&mut state, |lane| lane.phase = "PAUSED".into());
                return Ok(Some(500));
            }
        }
        Ok(Some(
            self.fenced(workload, self.work_once())
                .await?
                .unwrap_or(500),
        ))
    }

    pub(super) async fn data_attempt<T>(
        &self,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
        operation: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let _slot = tokio::time::timeout_at(deadline, self.transfer_slot(cancel))
            .await
            .map_err(|_| {
                kvalah_transport::TransportError::new(
                    kvalah_transport::Diagnostic::ResponseTimeout,
                    "UNAVAILABLE",
                )
            })??;
        self.fenced(Workload::ModelTransfer, operation)
            .await?
            .ok_or_else(|| {
                kvalah_transport::TransportError::new(
                    kvalah_transport::Diagnostic::Unavailable,
                    "UNAVAILABLE",
                )
                .into()
            })
    }

    pub(super) async fn fenced<T>(
        &self,
        workload: Workload,
        execute: impl std::future::Future<Output = Result<T>>,
    ) -> Result<Option<T>> {
        let Some(fence) = self.execution_fence.get() else {
            return execute.await.map(Some);
        };
        let fence = fence.clone();
        let permit = match tokio::task::spawn_blocking(move || {
            let mut permit = fence(workload)?;
            permit.before_dispatch()?;
            Ok::<_, std::io::Error>(permit)
        })
        .await
        .map_err(|_| {
            failure(
                ErrorCode::Unavailable,
                "Desktop ownership acquisition stopped",
            )
        })? {
            Ok(permit) => permit,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(_) => {
                return Err(failure(
                    ErrorCode::Unavailable,
                    "Desktop execution ownership is unavailable",
                ));
            }
        };
        let result = execute.await;
        if workload != Workload::ModelTransfer && self.snapshot().python_pid.is_some() {
            return Err(failure(
                ErrorCode::Unavailable,
                "Python did not confirm quiescence",
            ));
        }
        if !matches!(
            tokio::task::spawn_blocking(move || permit.quiesced()).await,
            Ok(Ok(()))
        ) {
            return Err(failure(
                ErrorCode::Unavailable,
                "Desktop execution ownership could not be released",
            ));
        }
        result.map(Some)
    }

    pub(super) async fn with_delivery_permit<T>(
        &self,
        job: &str,
        buffer: u64,
        deliver: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        const PERMIT_MS: u64 = 120_000;
        let permit = self.workload_permit(
            TrainingDemand {
                job,
                backend: Backend::Mock,
                model: None,
                context: 0,
                ram: buffer,
                disk: 0,
                traffic: 0,
                remaining_ms: PERMIT_MS,
            },
            Workload::ModelTransfer,
        )?;
        let live = async {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                self.allow_transfer_buffer(0, buffer)?;
                let at = self.moment();
                if !self.state.lock().unwrap().governor.renew_resources(
                    &permit,
                    at,
                    at.monotonic_ms + PERMIT_MS,
                ) {
                    return Err(failure(ErrorCode::Paused, "delivery permit withdrawn"));
                }
            }
        };
        let result = tokio::select! {
            result = deliver => result,
            stopped = live => stopped,
        };
        self.state
            .lock()
            .unwrap()
            .governor
            .release_quiesced(&permit);
        result
    }

    fn probe_error(&self, error: &crate::WorkerError) {
        let mut state = self.state.lock().unwrap();
        state.runtime = None;
        state.snapshot.ready = false;
        state.snapshot.runtime_error = Some(error.code().into());
    }

    pub(super) fn shared_cpu_budget(&self) -> u64 {
        (self.config.capacity.cpu_millicores * u64::from(self.config.policy.cpu_target_pct) / 100)
            .max(1)
    }

    pub(super) fn transfer_cpu_budget(&self) -> u64 {
        (self.shared_cpu_budget() / 5).max(1)
    }

    pub(super) fn shared_ram_limit(&self, state: &mut crate::State, reserve: u64) -> u64 {
        let held = state.governor.resources_held();
        if !held {
            state.shared_ram_epoch = state.sensors.ram_available_bytes.unwrap_or_default();
        }
        let reserve = if held {
            let policy = state.governor.policy();
            reserve
                .max(policy.ram_reserve_bytes())
                .max(policy.storage_reserve_bytes())
        } else {
            reserve
        };
        // Each new request checks present free bytes. Use the same combined
        // budget across active reservations because current free RAM already
        // reflects any committed buffers for those reservations.
        self.config
            .capacity
            .ram_bytes
            .min(state.shared_ram_epoch.saturating_sub(reserve))
    }

    async fn work_once(&self) -> Result<u64> {
        #[cfg(feature = "fault-injection")]
        if let Some(fixture) = self.fixture_evaluation.get() {
            return self.work_evaluation_fixture(fixture).await;
        }
        if let Some(lane) = &self.evaluation {
            return self.work_native_evaluation(lane).await;
        }
        self.reconcile().await?;
        if let Some(lane) = self.training.as_ref().filter(|_| self.has_fusion_consent()) {
            return self.work_fusion(lane).await;
        }
        let permitted = {
            let mut state = self.state.lock().unwrap();
            let d = state
                .governor
                .decide(self.moment(), Phase::Admission, false, None);
            if !d.run {
                self.lane_update_with(&mut state, |lane| lane.phase = "PAUSED".into());
            }
            d.run
        };
        if !permitted {
            return Ok(500);
        }
        let session = self.session()?;
        let bytes = self.available_transfer();
        let claimed = self.remote.post("/v2/tasks/claim",
            json!({"session_id":session,"available_payload_bytes":bytes.min(kvalah_core::MAX_SAFE_INTEGER)}),&self.stop).await?;
        if claimed["task"].is_null() {
            self.phase("IDLE", None);
            return Ok(claimed["retry_after_s"].as_u64().unwrap_or(5).clamp(1, 30) * 1_000);
        }
        let signature = claimed["signature"]
            .as_str()
            .ok_or_else(|| failure(ErrorCode::BadSignature, "missing assignment signature"))?;
        let task = Task::verify(
            claimed["task"].clone(),
            signature,
            &self.link.project,
            &self.link.device,
            &self.link.coordinator_key,
        )?;
        let lease = Lease::new(&task, self);
        self.renew_task(&task, &lease).await?;
        self.phase("PREPARING", Some(task.manifest.task_id.to_string()));
        let (result, ()) = tokio::join!(
            async {
                let result = self.compute_or_deliver(&task, &lease).await;
                lease.stop.cancel();
                result
            },
            self.keep_lease(&task, &lease),
        );
        match result {
            Err(error) if matches!(error.code(), "PAUSED" | "STOPPED") => {
                self.phase("PAUSED", None);
                Ok(500)
            }
            Err(error) => {
                self.phase("ERROR_RECOVERABLE", None);
                Err(error)
            }
            Ok(()) => {
                self.phase("IDLE", None);
                Ok(100)
            }
        }
    }

    pub(crate) async fn renew_task(&self, task: &Task, lease: &Lease) -> Result<()> {
        if lease.stop.is_cancelled() || self.remote.now() >= lease.round_end {
            return Err(failure(ErrorCode::LeaseExpired, "round authority expired"));
        }
        let started = Instant::now();
        let session = self.session()?;
        let phase = lease.phase.load(Ordering::Acquire);
        let reply = self.remote.post(&format!("/v2/tasks/{}/renew", task.manifest.task_id),
            json!({"session_id":session,"lease_id":task.manifest.lease_id,"phase":Lease::phase_name(phase)}),&lease.stop).await?;
        let expires = reply["lease_expires_at"]
            .as_u64()
            .filter(|end| *end <= lease.round_end)
            .ok_or_else(|| failure(ErrorCode::InvalidSchema, "renewal exceeded round authority"))?;
        let remaining = expires
            .checked_sub(self.remote.now())
            .filter(|left| *left <= task.fields.lease_ttl_seconds * 1500)
            .ok_or_else(|| failure(ErrorCode::LeaseExpired, "invalid renewed duration"))?;
        let mut deadline = lease.deadline.lock().unwrap();
        if expires >= deadline.server_ms {
            *deadline = Deadline {
                server_ms: expires,
                until: Instant::now() + Duration::from_millis(remaining),
            };
        }
        drop(deadline);
        let mut state = self.state.lock().unwrap();
        state.snapshot.renew_phases[usize::from(phase)] += 1;
        sample_latency(&mut state.snapshot.renew_rtt_ms, started);
        Ok(())
    }

    pub(crate) async fn keep_lease(&self, task: &Task, lease: &Lease) {
        while lease.check(self).is_ok() {
            let delay = (lease.remaining(self) / 3).clamp(100, 8_000);
            tokio::select! {
                _=lease.stop.cancelled()=>return,
                _=tokio::time::sleep(Duration::from_millis(delay))=>{},
            }
            if let Err(error) = self.renew_task(task, lease).await {
                self.note_error(&error);
                if !matches!(
                    error.code(),
                    "UNAVAILABLE" | "RATE_LIMITED" | "CLOCK_SKEW" | "SESSION_REQUIRED"
                ) {
                    break;
                }
            }
        }
        lease.stop.cancel();
    }

    async fn compute_or_deliver(&self, task: &Task, lease: &Lease) -> Result<()> {
        for entry in self.store.outbox.recoverable()? {
            let record = self.delivery_record(entry.key)?;
            if record.task.manifest.task_id == task.manifest.task_id {
                if record.task.manifest.lease_id != task.manifest.lease_id {
                    return Err(failure(ErrorCode::Stale, "outbox belongs to another lease"));
                }
                return self.deliver(record, Some(lease)).await;
            }
        }
        let requested =
            task.fields.base_adapter_bytes + task.fields.dataset_shard_bytes + RESULT_RESERVE;
        self.allow_transfer(requested)?;
        let started = Instant::now();
        self.authorize_transfer(task.fields.base_adapter_bytes)
            .await?;
        let base = self
            .remote
            .download(task.manifest.base_adapter_hash.0, &lease.stop)
            .await?;
        self.allow_transfer(task.fields.dataset_shard_bytes + RESULT_RESERVE)?;
        self.authorize_transfer(task.fields.dataset_shard_bytes)
            .await?;
        let rows = self
            .remote
            .download(task.manifest.dataset_shard_hash.0, &lease.stop)
            .await?;
        task.check_inputs(&base, &rows)?;
        {
            let mut state = self.state.lock().unwrap();
            state.snapshot.artifact_bytes += base.len() as u64 + rows.len() as u64;
            state.snapshot.artifact_ms += started.elapsed().as_secs_f64() * 1000.0;
        }
        lease.check(self)?;
        let directory = self.store.prepare(task, &base, &rows)?;
        match self.train(task, lease, &directory).await {
            Ok(result) => {
                let update = self.store.result(&directory)?;
                let record = task.result_meta(&result, &update, wall_ms())?;
                if self.inject_fault(FaultPoint::BeforeJournal) {
                    return Ok(());
                }
                let bytes = serde_json::to_vec(&record)
                    .map_err(|_| failure(ErrorCode::Internal, "could not journal update"))?;
                let started = Instant::now();
                let entry = self.store.outbox.put(&bytes, update.as_slice())?;
                {
                    let mut state = self.state.lock().unwrap();
                    state.snapshot.journal_bytes += entry.bytes;
                    state.snapshot.journal_ms += started.elapsed().as_secs_f64() * 1000.0;
                }
                if self.inject_fault(FaultPoint::AfterJournal) {
                    return Ok(());
                }
                self.deliver(self.delivery_record(entry.key)?, Some(lease))
                    .await
            }
            Err(error) => {
                if !matches!(error.code(), "PAUSED" | "STOPPED" | "LEASE_EXPIRED")
                    && lease.check(self).is_ok()
                    && let Ok(session) = self.session()
                {
                    let _ = self.remote.post(&format!("/v2/tasks/{}/abandon",task.manifest.task_id),
                        json!({"lease_id":task.manifest.lease_id,"session_id":session,"reason":error.code()}),&lease.stop).await;
                }
                Err(error)
            }
        }
    }

    pub(super) async fn supervisor(&self) -> Result<Supervisor> {
        if let Some(lane) = &self.evaluation {
            return self
                .native_evaluation_supervisor(lane, self.store.tasks.clone())
                .await;
        }
        let mut cfg =
            PythonConfig::new(self.config.python.clone(), self.config.python_root.clone());
        if let Some(plan) = self.native_plan() {
            if self.execution_fence.get().is_none() {
                return Err(failure(
                    ErrorCode::SetupRequired,
                    "Native training needs Desktop ownership",
                ));
            }
            cfg.native_training = Some(kvalah_python::NativeEvaluation {
                model: self
                    .training
                    .as_ref()
                    .ok_or_else(crate::invalid)?
                    .model
                    .directory
                    .clone(),
                backend: plan.backend.clone(),
                scratch: self.store.tasks.clone(),
            });
            return self.spawn_supervisor(cfg).await;
        }
        cfg.test_backend = true;
        cfg.test_worker_dir = Some(self.store.tasks.clone());
        cfg.fusion_model_dir = self
            .training
            .as_ref()
            .map(|lane| lane.model.directory.clone());
        self.spawn_supervisor(cfg).await
    }

    pub(super) async fn native_evaluation_supervisor(
        &self,
        lane: &crate::fusion_evaluation::NativeLane,
        scratch: std::path::PathBuf,
    ) -> Result<Supervisor> {
        let mut cfg =
            PythonConfig::new(self.config.python.clone(), self.config.python_root.clone());
        cfg.native_evaluation = Some(lane.python(scratch));
        self.spawn_supervisor(cfg).await
    }

    async fn spawn_supervisor(&self, mut cfg: PythonConfig) -> Result<Supervisor> {
        cfg.test_unix_guard = self.config.unix_guard.clone();
        cfg.threads = self
            .config
            .policy
            .cpu_threads(std::thread::available_parallelism().map_or(1, |n| n.get() as u32))
            .min(256) as usize;
        let supervisor = tokio::task::spawn_blocking(move || Supervisor::spawn(cfg))
            .await
            .map_err(|_| failure(ErrorCode::Unavailable, "could not start Python supervisor"))??;
        self.state.lock().unwrap().snapshot.python_pid = Some(supervisor.pid());
        Ok(supervisor)
    }

    pub(super) async fn finish_python(&self, supervisor: Supervisor) -> Result<()> {
        let result =
            tokio::task::spawn_blocking(move || supervisor.shutdown(Duration::from_millis(600)))
                .await
                .map_err(|_| {
                    failure(
                        ErrorCode::Unavailable,
                        "Python process cleanup did not complete",
                    )
                })?;
        if result.is_ok() {
            self.state.lock().unwrap().snapshot.python_pid = None;
        }
        Ok(result?)
    }

    pub(super) async fn checked_probe(
        &self,
        supervisor: &Supervisor,
        stop: &CancellationToken,
    ) -> Result<Runtime> {
        let root = self.config.python_root.join("kvalah_compute");
        let expected = tokio::task::spawn_blocking(move || identity::hash_package(&root))
            .await
            .map_err(|_| failure(ErrorCode::Unavailable, "runtime check did not complete"))?
            .map_err(|_| {
                failure(
                    ErrorCode::RuntimeRequired,
                    "could not hash the installed Sidecar",
                )
            })?;
        let fusion = self.training.as_ref().filter(|_| self.has_fusion_consent());
        let backend = if let Some(lane) = &self.evaluation {
            lane.model.backend_name()
        } else if let Some(lane) = fusion {
            lane.backend_name()
        } else {
            "mock"
        };
        let probe =
            readiness_reply(supervisor.begin("probe", json!({"backend":backend}))?, stop).await?;
        let evidence = identity::checked_probe(
            &probe,
            self.config.python.to_str().unwrap_or(""),
            backend,
            &self.config.app_version,
        )
        .filter(|_| probe["package_sha256"] == expected)
        .ok_or_else(|| {
            failure(
                ErrorCode::RuntimeMismatch,
                "loaded Sidecar identity does not match the configured runtime",
            )
        })?;
        let model_digest = fusion
            .map(|lane| lane.model.files_digest)
            .or_else(|| self.evaluation.as_ref().map(|lane| lane.model.files_digest));
        if let Some(digest) = model_digest {
            let model = readiness_reply(supervisor.begin_verify_fusion_model()?, stop).await?;
            if model["files_digest"] != json!(digest) {
                return Err(failure(
                    ErrorCode::ModelUnverified,
                    "configured Fusion model files changed",
                ));
            }
        }
        let cuda_uuid = probe["cuda_device_uuid"].as_str().map(str::to_owned);
        if backend == "cuda" && cuda_uuid.is_none() {
            return Err(failure(
                ErrorCode::RuntimeMismatch,
                "CUDA probe omitted physical device identity",
            ));
        }
        Ok(Runtime {
            evidence,
            package_digest: expected,
            mlx_training_precision: (backend == "mlx"
                && fusion.is_some()
                && self.evaluation.is_none())
            .then(|| mlx_training_precision(&probe))
            .transpose()?,
            cuda_uuid,
            checked_ms: wall_ms(),
            connection_epoch: self.state.lock().unwrap().snapshot.connection_epoch,
        })
    }

    async fn admitted_probe(&self) -> Result<()> {
        const VERIFY_RAM: u64 = 1 << 30;
        const VERIFY_WINDOW_MS: u64 = 120_000;
        let permit = self.workload_permit(
            TrainingDemand {
                job: "native-runtime-probe",
                backend: Backend::Mock,
                model: None,
                context: 0,
                ram: VERIFY_RAM,
                disk: 0,
                traffic: 0,
                remaining_ms: VERIFY_WINDOW_MS,
            },
            Workload::RuntimeProbe,
        )?;
        self.phase("VERIFYING_RUNTIME", None);
        let cancel = self.native_evaluation_stop.child_token();
        let done = CancellationToken::new();
        let (result, ()) = tokio::join!(
            async {
                let result = self.probe(&cancel).await;
                done.cancel();
                result
            },
            async {
                loop {
                    tokio::select! {
                        _ = done.cancelled() => break,
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                    }
                    let at = self.moment();
                    if !self
                        .state
                        .lock()
                        .unwrap()
                        .governor
                        .resource_active(&permit, at)
                    {
                        cancel.cancel();
                        break;
                    }
                }
            }
        );
        if self.snapshot().python_pid.is_none() {
            self.state
                .lock()
                .unwrap()
                .governor
                .release_quiesced(&permit);
        }
        self.phase("IDLE", None);
        result
    }

    async fn probe(&self, cancel: &CancellationToken) -> Result<()> {
        let epoch = self.state.lock().unwrap().snapshot.connection_epoch;
        let sidecar = self.supervisor().await?;
        let probe = self.checked_probe(&sidecar, cancel).await;
        self.finish_python(sidecar).await?;
        let runtime = probe?;
        let mut state = self.state.lock().unwrap();
        if epoch != state.snapshot.connection_epoch || !state.snapshot.connected {
            return Err(failure(
                ErrorCode::SessionRequired,
                "Worker connection changed during runtime probe",
            ));
        }
        let selected = if let Some(lane) = &self.evaluation {
            lane.model.backend_name()
        } else if self.has_fusion_consent() {
            self.training
                .as_ref()
                .ok_or_else(crate::invalid)?
                .backend_name()
        } else {
            "mock"
        };
        if runtime.evidence["backend"] != selected {
            return Err(failure(
                ErrorCode::RuntimeMismatch,
                "local backend selection changed during probe",
            ));
        }
        state.snapshot.runtime_checked_at_ms = Some(runtime.checked_ms);
        state.snapshot.runtime_error = None;
        state.snapshot.runtime = Some(runtime.evidence.clone());
        state.runtime = Some(runtime);
        self.wake.notify_one();
        Ok(())
    }

    fn permit(&self, task: &Task, lease: &Lease) -> Result<ResourcePermit> {
        self.training_permit(TrainingDemand {
            job: task.manifest.task_id.as_str(),
            backend: Backend::Mock,
            model: None,
            context: task.fields.max_length,
            ram: (128 << 20) + task.fields.base_adapter_bytes + task.fields.dataset_shard_bytes,
            disk: RESULT_RESERVE,
            traffic: RESULT_RESERVE,
            remaining_ms: lease.remaining(self),
        })
    }

    pub(super) fn training_permit(&self, req: TrainingDemand<'_>) -> Result<ResourcePermit> {
        self.workload_permit(req, Workload::Training)
    }

    pub(super) fn workload_permit(
        &self,
        req: TrainingDemand<'_>,
        workload: Workload,
    ) -> Result<ResourcePermit> {
        self.workload_permit_scoped(
            req,
            workload,
            false,
            workload == Workload::ModelTransfer,
            None,
        )
    }

    pub(super) fn signed_storage_permit(&self, req: TrainingDemand<'_>) -> Result<ResourcePermit> {
        self.workload_permit_scoped(req, Workload::ModelTransfer, true, false, None)
    }

    pub(super) fn staging_memory_permit(&self, req: TrainingDemand<'_>) -> Result<ResourcePermit> {
        self.workload_permit_scoped(req, Workload::ModelTransfer, false, false, None)
    }

    pub(super) fn native_training_permit(
        &self,
        req: TrainingDemand<'_>,
        vram: u64,
    ) -> Result<ResourcePermit> {
        let plan = self.native_plan().ok_or_else(crate::invalid)?;
        if plan.backend != req.backend || self.execution_fence.get().is_none() {
            return Err(failure(
                ErrorCode::ForbiddenScope,
                "GPU training requires a matching Desktop fence",
            ));
        }
        let sample = self.fresh_training_sample(plan)?;
        sample.admit(&self.config.policy, req.ram, vram)?;
        self.install_sensors(sample.sensors);
        self.workload_permit_scoped(req, Workload::Training, false, false, Some(vram))
    }

    fn workload_permit_scoped(
        &self,
        req: TrainingDemand<'_>,
        workload: Workload,
        signed_storage: bool,
        data_owner: bool,
        native_vram: Option<u64>,
    ) -> Result<ResourcePermit> {
        let at = self.moment();
        let mut state = self.state.lock().unwrap();
        let storage = workload == Workload::ModelTransfer;
        let probe = workload == Workload::RuntimeProbe;
        let (fingerprint, checked_context) = if storage || probe {
            (None, None)
        } else {
            let fingerprint = state
                .runtime
                .as_ref()
                .and_then(|r| {
                    serde_json::from_value::<RuntimeFingerprint>(r.evidence["fingerprint"].clone())
                        .ok()
                })
                .ok_or_else(|| {
                    failure(ErrorCode::RuntimeRequired, "worker has no checked runtime")
                })?;
            (
                Some(fingerprint),
                self.checked_context(state.snapshot.runtime.as_ref()),
            )
        };
        let available = state.sensors.ram_available_bytes;
        let cpu_budget = self.config.policy.cpu_target_pct;
        let policy = state.governor.policy();
        let reserve_ram = if signed_storage {
            policy.storage_reserve_bytes()
        } else {
            policy.ram_reserve_bytes()
        };
        let ram_bytes = req.ram;
        let requirement = Requirement {
            workload,
            backend: req.backend.clone(),
            // Storage transfers have no Python execution or model runtime contract.
            runtime: fingerprint,
            model: req.model,
            context: req.context,
            ram_bytes,
            vram_bytes: native_vram.unwrap_or(0),
            disk_bytes: req.disk,
            traffic_bytes: req.traffic,
            calibration: None,
        };
        let device = DeviceSnapshot {
            approved: if storage || probe {
                state.snapshot.connected
                    && state.snapshot.registration == Some(crate::Registration::Active)
            } else {
                state.snapshot.ready
            },
            drained: false,
            consent: true,
            allowed_workloads: vec![workload],
            heartbeat_at: state.snapshot.last_heartbeat_at_ms,
            transport_age_ms: Some(0),
            backend: Some(req.backend),
            runtime: fingerprint,
            runtime_observed_at: state.snapshot.runtime_checked_at_ms,
            model: req.model,
            calibration_key: None,
            preflight_ok: if probe {
                true
            } else if storage {
                self.config.capacity.transfers > 0
            } else {
                checked_context.is_some()
            },
            preflight_context: checked_context,
            ram_sample_age_ms: state
                .sensors
                .ram_observed_at
                .and_then(|t| at.wall_ms.checked_sub(t)),
            gpu_sample_age_ms: native_vram
                .and(state.sensors.ram_observed_at)
                .and_then(|t| at.wall_ms.checked_sub(t)),
            ram_available: available,
            ram_reserve: Some(reserve_ram),
            vram_free: native_vram
                .and(state.sensors.vram_total_bytes)
                .zip(state.sensors.vram_used_bytes)
                .and_then(|(t, v)| t.checked_sub(v)),
            vram_reserve: native_vram
                .map(|_| (policy.min_free_vram_gib * (1u64 << 30) as f64).ceil() as u64),
            worker_limit: self
                .config
                .policy
                .max_worker_mem_gib
                .map(|v| (v * (1_u64 << 30) as f64) as u64),
            memory_pressure: state
                .sensors
                .memory_pressure
                .unwrap_or(MemoryPressure::Unknown),
            temperature_c: state.sensors.temperature_c,
            temperature_limit_c: Some(self.config.policy.temp_limit_c),
            disk_available: Some(self.config.disk_available_bytes),
            traffic_remaining: Some(
                self.traffic_capacity(&state)
                    .saturating_sub(self.traffic_used()),
            ),
            cpu_budget_pct: Some(cpu_budget),
            gpu_duty_pct: Some(self.config.policy.gpu_target_pct),
            governor_allowed: true,
            busy: false,
        };
        let mut capacity = self.config.capacity;
        capacity.cpu_millicores = (capacity.cpu_millicores * u64::from(cpu_budget) / 100).max(1);
        let shared_evaluation = self.evaluation.is_some();
        let cpu = if storage && shared_evaluation {
            self.transfer_cpu_budget()
        } else if probe {
            self.shared_cpu_budget()
                .saturating_sub(self.transfer_cpu_budget())
                .max(1)
        } else {
            capacity.cpu_millicores
        };
        let live_ram_limit = available.unwrap_or(0).saturating_sub(reserve_ram);
        capacity.ram_bytes = if shared_evaluation {
            self.shared_ram_limit(&mut state, reserve_ram)
        } else {
            capacity.ram_bytes.min(live_ram_limit)
        };
        let demand = Demand {
            resources: Resources {
                cpu_millicores: cpu,
                ram_bytes,
                gpu_slots: u64::from(native_vram.is_some()),
                vram_bytes: native_vram.unwrap_or(0),
                // Signed Storage holds its RAM allowance through durable part
                // publication. Network slots are acquired per HTTP attempt.
                transfers: u64::from(data_owner),
                ..Resources::default()
            },
            priority: 0,
            preemptible: true,
            resident_model: None,
        };
        let request = PermitRequest {
            resource: "local-compute",
            job: req.job,
            requirement: &requirement,
            device: &device,
            deadline_ms: at.monotonic_ms + req.remaining_ms.min(120_000),
        };
        let reservation = if signed_storage {
            state
                .governor
                .reserve_signed_storage(request, demand, capacity, at)
        } else {
            state
                .governor
                .reserve_resources(request, demand, capacity, at)
        };
        if workload == Workload::ModelTransfer
            && reservation
                .as_ref()
                .is_err_and(|error| error.code == ErrorCode::ForbiddenScope)
            && let Err(reason) = kvalah_scheduler::admit(&requirement, &device, at.wall_ms)
        {
            return Err(kvalah_core::KvalahError::new(
                ErrorCode::ForbiddenScope,
                format!("Storage admission: {reason:?}"),
            )
            .into());
        }
        Ok(reservation?)
    }

    async fn train(&self, task: &Task, lease: &Lease, directory: &Path) -> Result<Value> {
        let permit = self.permit(task, lease)?;
        let supervisor = match self.supervisor().await {
            Ok(supervisor) => supervisor,
            Err(error) => {
                self.state
                    .lock()
                    .unwrap()
                    .governor
                    .release_quiesced(&permit);
                return Err(error);
            }
        };
        let outcome = self
            .train_on(&supervisor, task, lease, directory, &permit)
            .await;
        let cleanup = self.finish_python(supervisor).await;
        if cleanup.is_ok() {
            self.state
                .lock()
                .unwrap()
                .governor
                .release_quiesced(&permit);
        } else {
            self.stop();
        }
        cleanup?;
        outcome
    }

    async fn train_on(
        &self,
        python: &Supervisor,
        task: &Task,
        lease: &Lease,
        directory: &Path,
        permit: &ResourcePermit,
    ) -> Result<Value> {
        let actual = self.checked_probe(python, &lease.stop).await?;
        {
            let mut state = self.state.lock().unwrap();
            let expected = state
                .runtime
                .as_ref()
                .ok_or_else(|| failure(ErrorCode::RuntimeRequired, "missing runtime"))?;
            if expected.package_digest != actual.package_digest
                || expected.evidence != actual.evidence
            {
                return Err(failure(
                    ErrorCode::RuntimeMismatch,
                    "runtime drift since readiness probe",
                ));
            }
            state.snapshot.runtime_checked_at_ms = Some(wall_ms());
            state.snapshot.training_invocations += 1;
        }
        let mut request = python.begin_worker_train(task.sidecar_task(), directory, "mock")?;
        let outcome = self
            .wait_steps(python, &mut request, task, lease, permit)
            .await;
        if outcome.is_err() {
            let _ = tokio::task::spawn_blocking(move || request.cancel()).await;
        }
        outcome
    }

    async fn wait_steps(
        &self,
        python: &Supervisor,
        request: &mut Request,
        task: &Task,
        lease: &Lease,
        permit: &ResourcePermit,
    ) -> Result<Value> {
        let mut waiting = None;
        let mut step_at = self.moment().monotonic_ms;
        loop {
            // The Sidecar reader queues step events before publishing its
            // final result. Drain those events after observing the result.
            let reply = request.try_reply();
            for event in python
                .take_events()
                .into_iter()
                .filter(|e| e["id"] == request.id)
            {
                match event["type"].as_str() {
                    Some("permit_request") => waiting = event["step"].as_u64(),
                    Some("step") => self.on_step(task, lease, &event, step_at).await?,
                    Some("resumed") => {
                        self.state.lock().unwrap().snapshot.resumed_steps +=
                            event["step"].as_u64().unwrap_or(0);
                    }
                    _ => (),
                }
            }
            if let Some(reply) = reply {
                return Ok(reply?);
            }
            lease.check(self)?;
            if waiting == Some(0)
                && lease
                    .phase
                    .compare_exchange(PREPARE, COMPUTE, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                self.renew_task(task, lease).await?;
            }
            {
                let mut state = self.state.lock().unwrap();
                let at = self.moment();
                let can_continue = state.governor.renew_resources(
                    permit,
                    at,
                    at.monotonic_ms + lease.remaining(self).min(120_000),
                );
                if state.sensors.memory_pressure == Some(MemoryPressure::Critical)
                    || !can_continue && waiting.is_some()
                {
                    return Err(failure(ErrorCode::Paused, "resource permit withdrawn"));
                }
                if let Some(step) = waiting
                    && state.governor.resource_active(permit, at)
                {
                    lease.check(self)?;
                    request.permit_step(step)?;
                    lease.phase.store(COMPUTE, Ordering::Release);
                    self.lane_update_with(&mut state, |lane| lane.phase = "TRAINING".into());
                    waiting = None;
                    step_at = at.monotonic_ms;
                } else if waiting.is_some() {
                    self.lane_update_with(&mut state, |lane| lane.phase = "PAUSED".into());
                }
            }
            tokio::select! {
                _=lease.stop.cancelled()=>{},
                _=tokio::time::sleep(PAUSE_POLL)=>{},
            }
        }
    }

    async fn on_step(&self, task: &Task, lease: &Lease, event: &Value, started: u64) -> Result<()> {
        let at = self.moment();
        let ledger = {
            let mut state = self.state.lock().unwrap();
            let compute = event["compute_ms"]
                .as_f64()
                .filter(|value| value.is_finite() && *value >= 0.0)
                .ok_or_else(|| failure(ErrorCode::InvalidSchema, "invalid Sidecar step time"))?
                as u64;
            let wall = at.monotonic_ms.saturating_sub(started);
            let cpu = event["cpu_ms"]
                .as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .unwrap_or(0.0);
            state.governor.account(at, wall, 0, cpu as u64, 0, None);
            state.governor.after_step(compute.min(wall), started, at)?;
            state.snapshot.optimizer_steps += 1;
            state.snapshot.sidecar_step_cpu_ms += cpu;
            state.governor.ledger().clone()
        };
        self.store.save_ledger(&ledger)?;
        let Ok(session) = self.session() else {
            // Telemetry delivery is independent of local checkpoint validity.
            // A completed result still goes through the durable outbox.
            return Ok(());
        };
        let result = self.remote.post(&format!("/v2/tasks/{}/progress",task.manifest.task_id),
            json!({"lease_id":task.manifest.lease_id,"session_id":session,"step":event["step"],
                "steps":task.fields.local_steps,"supervised_tokens":event["supervised_tokens_total"],
                "loss":event["loss"],"state":"TRAINING"}),&lease.stop).await;
        if let Err(error) = result {
            self.note_error(&error.into());
        }
        Ok(())
    }
}

pub(crate) fn now_timestamp() -> Result<Timestamp> {
    Ok(Timestamp::try_from(wall_ms())?)
}
