//! Isolated Worker for the existing Coordinator HTTPS v2 protocol.
mod artifact;
mod delivery;
mod evaluation_sensors;
mod execution;
mod fusion_evaluation;
mod fusion_training;
mod paths;
pub use paths::unresolved_handoff;
mod storage_delivery;
mod task;
mod wire;

pub use evaluation_sensors::EvaluationSample;
#[cfg(feature = "fault-injection")]
pub use fusion_evaluation::EvaluationFixture;
pub use fusion_evaluation::EvaluationModel;
pub use fusion_training::FusionModel;
#[cfg(feature = "fuzzing")]
pub use wire::validate_lab_pairing;
pub use wire::{Enrollment, Keys};

use kvalah_core::{DeviceId, ErrorCode, KvalahError, SessionId, Timestamp};
use kvalah_governor::{Governor, Moment, Network, Phase, Policy, Reason, Resources, Sensors};
use kvalah_protocol::{
    dto::{DeviceSession, Registration},
    legacy::TEST_PROFILE,
};
use kvalah_scheduler::Workload;
use kvalah_storage::{FileOutbox, Profile};
use kvalah_transport::{CancellationToken, Diagnostic, TransportError, lifecycle::retry_delay};
use paths::Store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fmt,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;
pub use wire::verify_profile_boundary;
use wire::{Remote, WireResult, invalid, wall_ms};

#[derive(Debug)]
pub enum WorkerError {
    Core(KvalahError),
    Transport(TransportError),
    Python(kvalah_python::Error),
}

impl WorkerError {
    pub fn code(&self) -> &str {
        match self {
            Self::Core(e) => e.code.name(),
            Self::Transport(e) => &e.code,
            Self::Python(e) => e.code(),
        }
    }
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for WorkerError {}
impl From<KvalahError> for WorkerError {
    fn from(value: KvalahError) -> Self {
        Self::Core(value)
    }
}
impl From<TransportError> for WorkerError {
    fn from(value: TransportError) -> Self {
        Self::Transport(value)
    }
}
impl From<kvalah_python::Error> for WorkerError {
    fn from(value: kvalah_python::Error) -> Self {
        Self::Python(value)
    }
}
pub type Result<T> = std::result::Result<T, WorkerError>;

fn failure(code: ErrorCode, message: &'static str) -> WorkerError {
    KvalahError::new(code, message).into()
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferMode {
    Auto,
    Legacy,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum FaultPoint {
    BeforeJournal = 1,
    AfterJournal,
    AfterPart,
    AfterCommit,
    StorageCompleteAckLoss,
    EvaluationBeforeMetadata,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub python: PathBuf,
    pub python_root: PathBuf,
    pub app_version: String,
    pub policy: Policy,
    pub capacity: Resources,
    pub disk_available_bytes: u64,
    /// Local operator consent and verified CPU model for managed Fusion work.
    /// Older and legacy-only profiles leave both unset.
    #[serde(default)]
    pub fusion_opt_in: bool,
    #[serde(default)]
    pub fusion_model: Option<FusionModel>,
    /// Explicit local opt-in to evaluation-only work on a configured physical model.
    #[serde(default)]
    pub evaluation_model: Option<EvaluationModel>,
    /// An enrolled preview can settle an existing signed receipt after its
    /// compute runtime becomes unavailable. This scope grants no new claims.
    #[serde(default)]
    pub evaluation_delivery_opt_in: bool,
    /// Participate in Coordinator-owned, scoped Storage downloads.
    #[serde(default)]
    pub storage_opt_in: bool,
    /// Optional measured uplink capacity for large result bodies.
    #[serde(default)]
    pub data_path_bps: Option<u64>,
    pub transfer_mode: TransferMode,
    #[serde(skip)]
    pub unix_guard: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LaneSnapshot {
    pub phase: String,
    pub assignment: Option<String>,
    pub generation: Option<u64>,
    pub progress: Option<Value>,
    pub last_error: Option<String>,
    pub retry_at_ms: Option<u64>,
}

impl Default for LaneSnapshot {
    fn default() -> Self {
        Self {
            phase: "IDLE".into(),
            assignment: None,
            generation: None,
            progress: None,
            last_error: None,
            retry_at_ms: None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Lanes {
    pub storage: LaneSnapshot,
    pub delivery: LaneSnapshot,
    pub compute: LaneSnapshot,
}

#[derive(Clone, Debug, Serialize)]
pub struct ResearchTerminal {
    pub assignment: String,
    pub status: &'static str,
}

#[derive(Clone, Debug)]
pub struct ResearchObservation {
    pub connected: bool,
    pub compute: LaneSnapshot,
    pub terminals: VecDeque<ResearchTerminal>,
}

#[derive(Clone, Copy)]
enum WorkLane {
    Storage,
    Delivery,
    Compute,
}

impl WorkLane {
    fn get_mut(self, lanes: &mut Lanes) -> &mut LaneSnapshot {
        match self {
            Self::Storage => &mut lanes.storage,
            Self::Delivery => &mut lanes.delivery,
            Self::Compute => &mut lanes.compute,
        }
    }
}

tokio::task_local! {
    static WORK_LANE: WorkLane;
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Snapshot {
    pub live: bool,
    pub ready: bool,
    pub storage_ready: bool,
    pub transfer_blocking_reason: Option<Reason>,
    pub compute_blocking_reason: Option<Reason>,
    pub delivery_ready: bool,
    pub connected: bool,
    pub registration: Option<Registration>,
    pub phase: String,
    pub active_task: Option<String>,
    pub lanes: Lanes,
    #[serde(skip_serializing_if = "VecDeque::is_empty")]
    pub research_terminals: VecDeque<ResearchTerminal>,
    pub last_error: Option<String>,
    pub retry_at_ms: Option<u64>,
    pub connection_failures: u64,
    pub connection_epoch: u64,
    pub last_heartbeat_at_ms: Option<u64>,
    pub first_heartbeat_at_ms: Option<u64>,
    pub first_ready_at_ms: Option<u64>,
    pub runtime_checked_at_ms: Option<u64>,
    pub runtime_error: Option<String>,
    pub runtime: Option<Value>,
    pub python_pid: Option<u32>,
    pub optimizer_steps: u64,
    pub training_invocations: u64,
    pub evaluation_invocations: u64,
    pub evaluation_preflights: usize,
    pub evaluation_approved_preflights: usize,
    pub evaluation_sensor_reason: Option<String>,
    pub resumed_steps: u64,
    pub accepted: u64,
    pub committed: u64,
    pub chunks: u64,
    pub full_uploads: u64,
    pub heartbeat_rtt_ms: VecDeque<f64>,
    pub data_transfer: Value,
    pub staged_reused_parts: u64,
    pub staged_received_bytes: u64,
    pub renew_rtt_ms: VecDeque<f64>,
    pub renew_phases: [u64; 3],
    pub download_renew_retries: u64,
    pub fusion_upload_consent_cancellations: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_delivery: Option<storage_delivery::Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_admission: Option<storage_delivery::StorageAdmission>,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub charged_payload_bytes: u64,
    pub artifact_bytes: u64,
    pub artifact_ms: f64,
    pub journal_bytes: u64,
    pub journal_ms: f64,
    pub sidecar_step_cpu_ms: f64,
    pub worker_cpu_us: Option<u64>,
    pub worker_peak_rss_bytes: Option<u64>,
    pub injected_fault: Option<FaultPoint>,
}

struct Runtime {
    evidence: Value,
    package_digest: String,
    mlx_training_precision: Option<String>,
    cuda_uuid: Option<String>,
    checked_ms: u64,
    connection_epoch: u64,
}

struct State {
    snapshot: Snapshot,
    governor: Governor,
    shared_ram_epoch: u64,
    // A scheduling hint only. The signed outbox remains authoritative.
    pending_round_ack: Option<kvalah_core::Sha256Digest>,
    sensors: Sensors,
    runtime: Option<Runtime>,
}

impl State {
    fn runtime_fresh(&self, now: u64) -> bool {
        self.runtime.as_ref().is_some_and(|runtime| {
            runtime.connection_epoch == self.snapshot.connection_epoch
                && now
                    .checked_sub(runtime.checked_ms)
                    .is_some_and(|age| age <= 120_000)
        })
    }
}

pub struct Worker {
    store: Store,
    link: Enrollment,
    remote: Remote,
    config: Config,
    state: Mutex<State>,
    session: Mutex<Option<DeviceSession>>,
    recovery: Mutex<Option<TransportError>>,
    wake: Notify,
    stop: CancellationToken,
    started: AtomicBool,
    execution_fence: std::sync::OnceLock<ExecutionFence>,
    local_preflight: std::sync::OnceLock<(kvalah_core::Sha256Digest, u16)>,
    native_evaluation_stop: CancellationToken,
    data_slot: tokio::sync::Semaphore,
    clock: Instant,
    charged_payload_bytes: AtomicU64,
    training: Option<fusion_training::Lane>,
    training_outbox: Option<FileOutbox>,
    evaluation: Option<fusion_evaluation::NativeLane>,
    evaluation_outbox: Option<Arc<FileOutbox>>,
    fusion_consent: Mutex<Option<CancellationToken>>,
    storage_opt_in: AtomicBool,
    storage_stop: CancellationToken,
    storage_delivery: storage_delivery::Observation,
    #[cfg(feature = "fault-injection")]
    prove_storage_expiry: AtomicBool,
    traffic_day: AtomicU64,
    #[cfg(feature = "fault-injection")]
    armed_fault: std::sync::atomic::AtomicU8,
    #[cfg(feature = "fault-injection")]
    fixture_evaluation: std::sync::OnceLock<fusion_evaluation::FixtureLane>,
}

/// Optional Desktop-wide exclusion in addition to the Worker Governor's permits.
pub trait ExecutionPermit: Send {
    /// Called once inside the blocking grant task, before the execution future can be polled.
    fn before_dispatch(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn quiesced(self: Box<Self>) -> std::io::Result<()>;
}

pub type ExecutionFence =
    Arc<dyn Fn(Workload) -> std::io::Result<Box<dyn ExecutionPermit>> + Send + Sync>;

impl Worker {
    pub async fn pair(
        profile: Profile,
        config: Config,
        device: DeviceId,
        keys: Keys,
        invitation: &str,
        alias: &str,
    ) -> Result<Arc<Self>> {
        Self::pair_scoped(
            config,
            device,
            keys,
            invitation,
            alias,
            &CancellationToken::new(),
            |_| Ok(Some(profile)),
        )
        .await?
        .ok_or_else(|| failure(ErrorCode::Internal, "enrollment profile unavailable"))
    }

    pub async fn pair_scoped(
        config: Config,
        device: DeviceId,
        keys: Keys,
        invitation: &str,
        alias: &str,
        cancel: &CancellationToken,
        profile: impl FnOnce(&Enrollment) -> kvalah_core::Result<Option<Profile>>,
    ) -> Result<Option<Arc<Self>>> {
        let mut store = None;
        let link = wire::enroll(invitation, device, keys.clone(), alias, cancel, |link| {
            let setup = || {
                let Some(profile) = profile(link)? else {
                    return Ok(crate::wire::PairStage::Enrolled);
                };
                let selected = Store::open(profile)?;
                let stage = selected.stage_enrollment(link)?;
                store = Some(selected);
                Ok::<_, kvalah_core::KvalahError>(stage)
            };
            setup().map_err(|e| TransportError::new(Diagnostic::Unknown, e.code.name()))
        })
        .await?;
        let Some(store) = store else {
            return Ok(None);
        };
        store.save_enrollment(&link)?;
        Self::open(store, config, link, keys).await.map(Some)
    }

    pub async fn reopen(profile: Profile, config: Config, keys: Keys) -> Result<Arc<Self>> {
        let store = Store::open(profile)?;
        let link = store.enrollment()?;
        Self::open(store, config, link, keys).await
    }

    async fn open(store: Store, config: Config, link: Enrollment, keys: Keys) -> Result<Arc<Self>> {
        let remote = Remote::enrolled(&link, keys, config.data_path_bps)?;
        store.recover_storage_gets().await?;
        let now = wall_ms();
        let charged_payload_bytes = store.traffic_used(Timestamp::try_from(now)?).await?;
        if (config.evaluation_model.is_some() || config.evaluation_delivery_opt_in)
            && (config.fusion_model.is_some() || config.fusion_opt_in)
        {
            return Err(failure(
                ErrorCode::Conflict,
                "Configure a separate evaluation-only Worker profile",
            ));
        }
        let consent = config.evaluation_model.is_none()
            && !config.evaluation_delivery_opt_in
            && (config.fusion_opt_in
                || config
                    .fusion_model
                    .as_ref()
                    .is_none_or(|model| model.native.is_none()))
            && store.fusion_consent(config.fusion_opt_in && config.fusion_model.is_some())?;
        let training_outbox = (consent || config.fusion_model.is_some())
            .then(|| store.training_outbox())
            .transpose()?;
        let training = config
            .fusion_model
            .as_ref()
            .map(fusion_training::Lane::open)
            .transpose();
        let evaluation_outbox =
            if config.evaluation_model.is_some() || config.evaluation_delivery_opt_in {
                Some(store.evaluation_outbox()?)
            } else if !consent && config.fusion_model.is_none() {
                store.existing_evaluation_outbox()?
            } else {
                None
            }
            .map(Arc::new);
        let evaluation = config
            .evaluation_model
            .as_ref()
            .map(fusion_evaluation::NativeLane::open)
            .transpose();
        let (training, evaluation, runtime_error) = match (training, evaluation) {
            (Ok(training), Ok(evaluation)) => (training, evaluation, None),
            (Err(error), _) | (_, Err(error))
                if (config.storage_opt_in || consent || evaluation_outbox.is_some())
                    && error.code() == "SETUP_REQUIRED" =>
            {
                (None, None, Some(error.code().to_string()))
            }
            (Err(error), _) | (_, Err(error)) => return Err(error),
        };
        let mut governor = Governor::new(config.policy.clone(), store.ledger()?)?;
        governor.set_online(false);
        let stop = CancellationToken::new();
        Ok(Arc::new(Self {
            store,
            training,
            training_outbox,
            evaluation,
            evaluation_outbox,
            fusion_consent: Mutex::new(consent.then(|| stop.child_token())),
            storage_opt_in: AtomicBool::new(config.storage_opt_in),
            storage_stop: stop.child_token(),
            native_evaluation_stop: stop.child_token(),
            data_slot: tokio::sync::Semaphore::new(1),
            storage_delivery: storage_delivery::Observation::default(),
            #[cfg(feature = "fault-injection")]
            prove_storage_expiry: AtomicBool::new(false),
            config,
            link,
            remote,
            state: Mutex::new(State {
                snapshot: Snapshot {
                    phase: "CONNECTING".into(),
                    runtime_error,
                    ..Snapshot::default()
                },
                governor,
                shared_ram_epoch: 0,
                pending_round_ack: None,
                sensors: Sensors::default(),
                runtime: None,
            }),
            session: Mutex::new(None),
            recovery: Mutex::new(None),
            wake: Notify::new(),
            stop,
            started: AtomicBool::new(false),
            execution_fence: std::sync::OnceLock::new(),
            local_preflight: std::sync::OnceLock::new(),
            clock: Instant::now(),
            charged_payload_bytes: AtomicU64::new(charged_payload_bytes),
            traffic_day: AtomicU64::new(now / 86_400_000),
            #[cfg(feature = "fault-injection")]
            armed_fault: std::sync::atomic::AtomicU8::new(0),
            #[cfg(feature = "fault-injection")]
            fixture_evaluation: std::sync::OnceLock::new(),
        }))
    }

    pub fn native_evaluation_configured(&self) -> bool {
        self.evaluation.is_some()
    }

    pub fn device(&self) -> &DeviceId {
        &self.link.device
    }

    pub fn enrollment(&self) -> &Enrollment {
        &self.link
    }

    pub fn bind_device_budget(&self, budget: Arc<dyn kvalah_governor::DeviceBudget>) -> Result<()> {
        if self.started.load(Ordering::Acquire) {
            return Err(failure(ErrorCode::Conflict, "Worker already running"));
        }
        self.state
            .lock()
            .map_err(|_| failure(ErrorCode::Internal, "Worker state unavailable"))?
            .governor
            .bind_budget(budget)?;
        Ok(())
    }

    pub fn fence_execution(&self, fence: ExecutionFence) -> Result<()> {
        if self.started.load(Ordering::Acquire) || self.execution_fence.set(fence).is_err() {
            return Err(failure(
                ErrorCode::Conflict,
                "Worker ownership fence already initialized",
            ));
        }
        Ok(())
    }

    pub fn refresh_connection(&self) {
        self.wake.notify_one();
    }

    pub fn bind_local_preflight(
        &self,
        runtime: kvalah_core::Sha256Digest,
        context: u16,
    ) -> Result<()> {
        if self.started.load(Ordering::Acquire)
            || !matches!(context, 256 | 512)
            || self.local_preflight.set((runtime, context)).is_err()
        {
            return Err(failure(
                ErrorCode::Conflict,
                "Worker preflight is invalid or already bound",
            ));
        }
        Ok(())
    }

    fn checked_context(&self, evidence: Option<&Value>) -> Option<u16> {
        if let Some(n) = self.native_plan() {
            let expected = &n.preflight["profile"];
            return evidence
                .filter(|r| {
                    r["backend"] == expected["backend"]
                        && r["fingerprint"] == expected["runtime_fingerprint"]
                })
                .and_then(|_| expected["context"].as_u64()?.try_into().ok());
        }
        if let Some(lane) = &self.evaluation {
            return evidence
                .filter(|value| value["backend"] == json!(lane.model.backend))
                .and_then(|value| match self.local_preflight.get() {
                    Some((fingerprint, context))
                        if value["fingerprint"]
                            .as_str()
                            .and_then(|digest| digest.parse().ok())
                            == Some(*fingerprint) =>
                    {
                        Some(lane.model.max_context.min(*context))
                    }
                    None => Some(lane.model.max_context),
                    _ => None,
                });
        }
        self.local_preflight
            .get()
            .map_or(Some(512), |(fingerprint, context)| {
                (evidence
                    .and_then(|e| e["fingerprint"].as_str())
                    .and_then(|s| s.parse().ok())
                    == Some(*fingerprint))
                .then_some(*context)
            })
    }

    pub fn admission(&self) -> kvalah_governor::Decision {
        self.state
            .lock()
            .unwrap()
            .governor
            .decide(self.moment(), Phase::Admission, false, None)
    }

    pub fn set_fusion_consent(&self, enabled: bool) -> Result<()> {
        #[cfg(feature = "fault-injection")]
        if enabled && self.fixture_evaluation.get().is_some() {
            return Err(failure(
                ErrorCode::Conflict,
                "evaluation fixture owns the selected runtime",
            ));
        }
        if enabled && self.training.is_none() {
            return Err(failure(
                ErrorCode::ModelRequired,
                "configure a Fusion model before granting consent",
            ));
        }
        let mut state = self.state.lock().unwrap();
        let mut consent = self.fusion_consent.lock().unwrap();
        self.store.save_fusion_consent(enabled)?;
        if consent.is_some() != enabled {
            if let Some(token) = consent.take() {
                token.cancel();
            }
            if enabled {
                *consent = Some(self.stop.child_token());
            }
            state.runtime = None;
            state.snapshot.runtime = None;
            state.snapshot.runtime_checked_at_ms = None;
            state.snapshot.ready = false;
            self.wake.notify_one();
        }
        Ok(())
    }

    fn has_fusion_consent(&self) -> bool {
        self.fusion_consent.lock().unwrap().is_some()
    }

    fn fusion_stop(&self) -> Result<CancellationToken> {
        self.fusion_consent
            .lock()
            .unwrap()
            .as_ref()
            .filter(|stop| !stop.is_cancelled())
            .cloned()
            .ok_or_else(|| failure(ErrorCode::Stopped, "managed training consent withdrawn"))
    }

    pub fn admission_sensors(&self) -> Sensors {
        self.state.lock().unwrap().sensors.clone()
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut state = self.state.lock().unwrap();
        let mut result = state.snapshot.clone();
        result.storage_delivery = self.storage_delivery.report();
        result.storage_admission = self.storage_delivery.pending_admission(self.remote.now());
        if let Some(report) = &result.storage_delivery {
            let lane = &mut result.lanes.storage;
            lane.assignment = Some(report.id.to_string());
            lane.generation = Some(report.generation);
            lane.progress = Some(json!({"phase":report.phase,"bytes":report.durable_bytes,
                "total":report.bytes,"verified_parts":report.durable.len()}));
            if report.error.is_some() {
                lane.last_error.clone_from(&report.error);
            }
        }
        let now = wall_ms();
        if result
            .last_heartbeat_at_ms
            .is_some_and(|seen| now.saturating_sub(seen) >= 30_000)
        {
            result.connected = false;
        }
        result.ready = result.ready
            && result.connected
            && state.runtime_fresh(now)
            && self.checked_context(result.runtime.as_ref()).is_some()
            && (self.evaluation.is_none() || !self.native_evaluation_stop.is_cancelled());
        Self::summarize_lanes(&mut result);
        let at = self.moment();
        self.observe_storage_memory(state.governor.transfer_buffer_limit(at));
        let transfer = state.governor.signed_storage_decision(at, 0);
        let buffer = result
            .storage_delivery
            .as_ref()
            .filter(|report| report.phase == "interrupted")
            .map_or(0, |report| {
                kvalah_storage::delivery::part_buffer_bytes(report.chunk_bytes.min(report.bytes))
            });
        result.transfer_blocking_reason = state.governor.signed_storage_decision(at, buffer).reason;
        result.compute_blocking_reason = state.governor.observe_admission(at).reason;
        result.storage_ready = self.storage_ready(&result) && transfer.run;
        result.delivery_ready = result.connected
            && result.registration == Some(Registration::Active)
            && state.governor.transfer_decision(at, 0).run
            && (self.remote.training.load(Ordering::Acquire) && self.has_fusion_consent()
                || self.remote.evaluation.load(Ordering::Acquire)
                    && self.evaluation_outbox.is_some()
                    && (self.evaluation.is_some() || self.config.evaluation_delivery_opt_in)
                    && !self.native_evaluation_stop.is_cancelled());
        result.bytes_in = self.remote.bytes_in.load(Ordering::Relaxed);
        result.bytes_out = self.remote.bytes_out.load(Ordering::Relaxed);
        result.charged_payload_bytes = self.traffic_used();
        result.data_transfer = self.remote.network_report();
        if let Ok(usage) = kvalah_platform::process_usage() {
            result.worker_cpu_us = Some(usage.cpu_us);
            result.worker_peak_rss_bytes = Some(usage.peak_rss_bytes);
        }
        result
    }

    pub fn research_observation(&self) -> ResearchObservation {
        let state = self.state.lock().unwrap();
        let snapshot = &state.snapshot;
        ResearchObservation {
            connected: snapshot.connected
                && snapshot
                    .last_heartbeat_at_ms
                    .is_some_and(|seen| wall_ms().saturating_sub(seen) < 30_000),
            compute: snapshot.lanes.compute.clone(),
            terminals: snapshot.research_terminals.clone(),
        }
    }

    fn storage_ready(&self, snapshot: &Snapshot) -> bool {
        self.storage_opt_in.load(Ordering::Acquire)
            && self.remote.storage_delivery.load(Ordering::Acquire)
            && snapshot.connected
            && matches!(snapshot.registration, Some(Registration::Active))
    }

    pub fn set_sensors(&self, mut sample: Sensors) {
        if self.evaluation.is_some() {
            // The native Evaluation sampler owns GPU readings. A generic
            // platform sample still supplies RAM when that sampler is offline.
            let state = self.state.lock().unwrap();
            sample.vram_total_bytes = state.sensors.vram_total_bytes;
            sample.vram_used_bytes = state.sensors.vram_used_bytes;
            sample.temperature_c = state.sensors.temperature_c;
        }
        if sample.ram_available_bytes.is_some() && sample.ram_observed_at.is_none() {
            sample.ram_observed_at = Some(wall_ms());
        }
        self.install_sensors(sample);
    }

    fn install_sensors(&self, sample: Sensors) {
        let mut state = self.state.lock().unwrap();
        state.governor.set_sensors(sample.clone());
        state.sensors = sample;
        self.observe_storage_memory(state.governor.transfer_buffer_limit(self.moment()));
    }

    pub fn enable_locally(&self, enabled: bool) {
        self.state.lock().unwrap().governor.enable_locally(enabled);
        self.wake.notify_one();
    }

    pub fn revoke_storage(&self) {
        self.storage_opt_in.store(false, Ordering::Release);
        self.storage_stop.cancel();
        self.wake.notify_one();
    }

    pub fn revoke_evaluation(&self) {
        self.native_evaluation_stop.cancel();
        self.wake.notify_one();
    }

    pub fn pause_locally(&self, paused: bool) {
        self.state.lock().unwrap().governor.pause_locally(paused);
        self.wake.notify_one();
    }

    pub fn pause_administratively(&self, paused: bool) {
        self.state
            .lock()
            .unwrap()
            .governor
            .pause_administratively(paused);
        self.wake.notify_one();
    }

    pub fn request_yield(&self, priority: u8) -> usize {
        self.state.lock().unwrap().governor.request_yield(priority)
    }

    pub fn stop(&self) {
        self.stop.cancel();
        self.wake.notify_one();
    }

    #[cfg(feature = "fault-injection")]
    pub fn arm_fault(&self, point: FaultPoint) {
        self.armed_fault.store(point as u8, Ordering::Release);
    }

    fn inject_fault(&self, _point: FaultPoint) -> bool {
        #[cfg(feature = "fault-injection")]
        if self
            .armed_fault
            .compare_exchange(_point as u8, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.state.lock().unwrap().snapshot.injected_fault = Some(_point);
            self.stop();
            return true;
        }
        false
    }

    pub async fn run(self: &Arc<Self>) -> Result<()> {
        if self.started.swap(true, Ordering::AcqRel) {
            return Err(failure(ErrorCode::Conflict, "Worker already started"));
        }
        self.state.lock().unwrap().snapshot.live = true;
        let (_, work, _) = tokio::join!(self.run_connection(), self.run_work(), self.report_link());
        self.remote.close();
        let mut state = self.state.lock().unwrap();
        state.snapshot.live = false;
        state.snapshot.ready = false;
        state.snapshot.connected = false;
        state.snapshot.phase = "STOPPED".into();
        work
    }

    /// The owner joins the Worker first. Drain queued durable operations and
    /// wait for the SQLite actor to release the profile before replacing it.
    pub async fn close(&self) -> Result<()> {
        if !self.stop.is_cancelled() || self.state.lock().unwrap().snapshot.live {
            return Err(failure(ErrorCode::Conflict, "Worker has not stopped"));
        }
        self.store.close().await?;
        Ok(())
    }

    fn moment(&self) -> Moment {
        let now = wall_ms();
        let (day, minute) = kvalah_platform::calendar::local(now).unwrap_or((0, u16::MAX));
        Moment {
            wall_ms: now,
            monotonic_ms: self.clock.elapsed().as_millis() as u64,
            day,
            minute,
        }
    }

    fn summarize_lanes(snapshot: &mut Snapshot) {
        if !snapshot.connected {
            return;
        }
        let lanes = [
            &snapshot.lanes.compute,
            &snapshot.lanes.storage,
            &snapshot.lanes.delivery,
        ];
        if let Some(lane) = lanes
            .iter()
            .find(|lane| lane.phase != "IDLE" && lane.assignment.is_some())
            .or_else(|| lanes.iter().find(|lane| lane.phase != "IDLE"))
        {
            snapshot.phase.clone_from(&lane.phase);
            snapshot.active_task.clone_from(&lane.assignment);
        } else {
            snapshot.phase = "IDLE".into();
            snapshot.active_task = None;
        }
        if snapshot.last_error.is_none() {
            snapshot.last_error = lanes.iter().find_map(|lane| lane.last_error.clone());
        }
    }

    fn phase(&self, phase: &str, task: Option<String>) {
        self.lane_update(|lane| {
            if lane.assignment != task {
                lane.generation = None;
                lane.progress = None;
            }
            lane.phase = phase.into();
            lane.assignment = task;
        });
    }

    fn research_terminal(snapshot: &mut Snapshot, assignment: &str, status: &'static str) {
        let terminal = &mut snapshot.research_terminals;
        if terminal.iter().any(|entry| entry.assignment == assignment) {
            return;
        }
        if terminal.len() >= 32 {
            terminal.pop_front();
        }
        terminal.push_back(ResearchTerminal {
            assignment: assignment.to_owned(),
            status,
        });
    }

    fn lane_update(&self, update: impl FnOnce(&mut LaneSnapshot)) {
        self.lane_update_with(&mut self.state.lock().unwrap(), update);
    }

    fn lane_update_with(&self, state: &mut State, update: impl FnOnce(&mut LaneSnapshot)) {
        let _ = WORK_LANE.try_with(|lane| update(lane.get_mut(&mut state.snapshot.lanes)));
    }

    fn session(&self) -> Result<SessionId> {
        self.session
            .lock()
            .unwrap()
            .as_ref()
            .filter(|s| matches!(s.state, Registration::Active))
            .map(|s| s.session_id.clone())
            .ok_or_else(|| failure(ErrorCode::SessionRequired, "session is not active"))
    }

    fn note_error(&self, error: &WorkerError) {
        let scoped = WORK_LANE.try_with(|_| ()).is_ok();
        if scoped {
            self.lane_update(|lane| lane.last_error = Some(error.code().into()));
        } else {
            self.state.lock().unwrap().snapshot.last_error = Some(error.code().into());
        }
        let WorkerError::Transport(error) = error else {
            return;
        };
        if (scoped || error.channel == Some(kvalah_transport::Channel::Data))
            && !error.terminal()
            && matches!(error.code.as_str(), "UNAVAILABLE" | "RATE_LIMITED")
            && self
                .state
                .lock()
                .unwrap()
                .snapshot
                .last_heartbeat_at_ms
                .is_some_and(|at| wall_ms().abs_diff(at) < 20_000)
        {
            // A workload endpoint may be busy while the signed heartbeat
            // still confirms the session. Only the affected role backs off.
            if std::env::var_os("KVALAH_LAB_PROFILE_PHASES").is_some() {
                eprintln!(
                    "{}",
                    json!({"event":"isolated_data_retry","id":error.correlation_id,
                    "code":error.code,"phase":format!("{:?}",error.phase)})
                );
            }
            return;
        }
        if error.terminal()
            || matches!(
                error.category,
                Diagnostic::DnsError
                    | Diagnostic::ConnectTimeout
                    | Diagnostic::TlsError
                    | Diagnostic::ConnectionReset
                    | Diagnostic::ResponseTimeout
                    | Diagnostic::Unavailable
                    | Diagnostic::SessionRequired
            )
            || error.code == "CLOCK_SKEW"
        {
            let mut pending = self.recovery.lock().unwrap();
            if !pending.as_ref().is_some_and(TransportError::terminal) {
                *pending = Some(error.clone());
            }
            self.wake.notify_one();
        }
    }

    fn offline(&self, error: &TransportError, retry_at: Option<u64>) {
        let mut state = self.state.lock().unwrap();
        state.governor.set_online(false);
        state.snapshot.connected = false;
        state.snapshot.ready = false;
        state.snapshot.last_error = Some(error.code.clone());
        state.snapshot.retry_at_ms = retry_at;
        state.snapshot.connection_failures += 1;
    }

    async fn run_connection(&self) {
        let mut failed = None;
        let mut failures = 0;
        let mut sync = true;
        while !self.stop.is_cancelled() {
            let error = self.recovery.lock().unwrap().take().or(failed.take());
            if let Some(error) = error {
                if error.terminal() {
                    self.offline(&error, None);
                    self.stop();
                    return;
                }
                // Beyond the initial recovery burst, probe once per cooldown.
                // A long partition keeps the Worker offline and its outbox intact.
                failures = (failures + 1).min(6);
                if error.code == "SESSION_REQUIRED" {
                    self.session.lock().unwrap().take();
                }
                if failures == 1 {
                    if std::env::var_os("KVALAH_LAB_PROFILE_PHASES").is_some() {
                        eprintln!(
                            "{}",
                            json!({"event":"path_reset","id":error.correlation_id,
                            "code":error.code,"phase":format!("{:?}",error.phase)})
                        );
                    }
                    self.remote.reset_path();
                }
                let sample = wire::random()
                    .map(u16::from_le_bytes)
                    .unwrap_or(u16::MAX / 2);
                let delay = retry_delay(failures, sample, error.retry_after);
                self.offline(
                    &error,
                    Some(wall_ms().saturating_add(delay.as_millis() as u64)),
                );
                tokio::select! { _ = self.stop.cancelled()=>return, _ = tokio::time::sleep(delay)=>{} }
                sync = true;
            }
            if sync {
                if let Err(error) = self.remote.synchronize(&self.stop).await {
                    failed = Some(error);
                    continue;
                }
                sync = false;
            }
            let current = self.session.lock().unwrap().clone();
            let session = match current {
                Some(session) => session,
                None => match self.open_session().await {
                    Ok(session) => session,
                    Err(error) => {
                        failed = Some(error);
                        continue;
                    }
                },
            };
            match self.heartbeat(&session).await {
                Ok(()) => failures = 0,
                Err(error) => {
                    failed = Some(error);
                    continue;
                }
            }
            let cadence = Duration::from_secs(session.heartbeat_s.get());
            tokio::select! {
                _ = self.stop.cancelled()=>return,
                _ = self.wake.notified()=>{},
                _ = tokio::time::sleep(cadence)=>{},
            }
        }
    }

    async fn report_link(&self) {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut previous = None;
        let mut last_probe = None;
        loop {
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => return,
                _ = tick.tick() => {}
            }
            let (active, bytes) = self.remote.receive_progress();
            let version_two = self.remote.link_sampling_v2.load(Ordering::Acquire);
            let idle_probe = version_two
                && self.config.storage_opt_in
                && self.state.lock().unwrap().snapshot.connected;
            if (!active && !idle_probe) || !self.remote.link_sampling.load(Ordering::Acquire) {
                previous = None;
                continue;
            }
            let Ok(session) = self.session() else {
                continue;
            };
            let now = Instant::now();
            if !active && last_probe.is_some_and(|at| now - at < Duration::from_millis(1500)) {
                continue;
            }
            last_probe = Some(now);
            let mut sample = json!({"session_id":session.as_str()});
            if let Some((at, before, rtt, old_session)) = previous.as_ref()
                && old_session == &session
            {
                let interval = now.saturating_duration_since(*at).as_millis() as u64;
                sample["interval_ms"] = json!(interval);
                sample["payload_bytes"] = json!(bytes.saturating_sub(*before));
                sample["control_rtt_ms"] = json!(rtt);
                if version_two {
                    sample["received_payload_total"] = json!(bytes);
                    sample["control_age_ms"] = json!(interval.saturating_sub(*rtt));
                }
            }
            let result = tokio::time::timeout(
                Duration::from_millis(2500),
                self.remote.link_sample(sample, &self.stop),
            )
            .await;
            previous = matches!(result, Ok(Ok(_)))
                .then(|| (now, bytes, now.elapsed().as_millis() as u64, session));
        }
    }

    async fn open_session(&self) -> WireResult<DeviceSession> {
        let body = self
            .remote
            .post("/v2/devices/session", json!({}), &self.stop)
            .await?;
        let session: DeviceSession = serde_json::from_value(body).map_err(|_| invalid())?;
        if !(1..=60).contains(&session.heartbeat_s.get()) {
            return Err(invalid());
        }
        self.session.lock().unwrap().replace(session.clone());
        Ok(session)
    }

    async fn heartbeat(&self, session: &DeviceSession) -> WireResult<()> {
        let evaluation = self
            .evaluation
            .as_ref()
            .map(|lane| self.evaluation_sample(lane));
        let native = self.native_plan();
        let evaluation = evaluation.or_else(|| native.map(|plan| self.fresh_training_sample(plan)));
        let (heartbeat_ram, heartbeat_vram) = native
            .map_or(Ok((0, 0)), |n| n.demand())
            .unwrap_or((u64::MAX, u64::MAX));
        let sensor_reason = evaluation.as_ref().and_then(|sample| match sample {
            Ok(sample) => sample
                .admit(&self.config.policy, heartbeat_ram, heartbeat_vram)
                .err()
                .map(|error| error.code.name().to_owned()),
            Err(error) => Some(error.code().to_owned()),
        });
        let evaluation = evaluation.and_then(|sample| sample.ok());
        if self.config.evaluation_model.is_some() || native.is_some() {
            self.install_sensors(evaluation.as_ref().map_or_else(
                || evaluation_sensors::transfer_sensors(wall_ms()).unwrap_or_default(),
                |sample| sample.sensors.clone(),
            ));
        }
        let body = {
            let mut state = self.state.lock().unwrap();
            let at = self.moment();
            // A new signed heartbeat is allowed to restore connection state.
            let eligibility = state.governor.decide(at, Phase::Admission, false, None);
            state.snapshot.evaluation_sensor_reason = sensor_reason;
            let checked_context = self.checked_context(state.snapshot.runtime.as_ref());
            let probed = state.runtime_fresh(at.wall_ms) && checked_context.is_some();
            let network = self
                .traffic_capacity(&state)
                .saturating_sub(self.traffic_used());
            #[allow(unused_mut)]
            let mut report = json!({
                "session_id":session.session_id,
                "capabilities":{
                    "backend":"mock","preflight_ok":probed,"preflight_max_length":checked_context,"runtime_version":"kvalah-compute-sidecar/0.4.0",
                    "variants":[{"profile_id":TEST_PROFILE,"variant_id":"mock","files_digest":null}],
                    "runtime": state.snapshot.runtime.as_ref().map(|v| &v["runtime"]),
                },
                "runtime_version":"kvalah-compute-sidecar/0.4.0",
                "status":{"state":state.snapshot.lanes.compute.phase,"eligible":eligibility.run && probed && network>0,
                         "blocking_reason":eligibility.reason},
                "metrics":{
                    "ram_available_bytes":state.sensors.ram_available_bytes,
                    "ram_sample_age_ms":state.sensors.ram_observed_at.and_then(|t| wall_ms().checked_sub(t)),
                    "traffic_remaining":network,"disk_free_bytes":self.config.disk_available_bytes,
                    "temperature_c":state.sensors.temperature_c,
                    "fusion_ram_reserve_bytes":(self.config.policy.min_free_ram_gib*(1_u64<<30) as f64).ceil() as u64,
                    "fusion_duty_pct":self.config.policy.gpu_target_pct,
                    "network_link":self.remote.network_report(),
                }
            });
            #[cfg(feature = "fault-injection")]
            if let Some(fixture) = self.fixture_evaluation.get() {
                fixture.heartbeat(&mut report, &state.sensors, probed);
            }
            if let Some(lane) = self.training.as_ref().filter(|_| self.has_fusion_consent()) {
                lane.heartbeat(
                    &mut report,
                    &state,
                    &self.config,
                    probed,
                    evaluation.as_ref(),
                    self.execution_fence.get().is_some(),
                );
            }
            if let Some(model) = &self.config.evaluation_model {
                if let Some((sample, runtime, lane)) = evaluation
                    .as_ref()
                    .zip(state.runtime.as_ref())
                    .and_then(|(sample, runtime)| {
                        self.evaluation.as_ref().map(|lane| (sample, runtime, lane))
                    })
                    .filter(|_| probed && !self.native_evaluation_stop.is_cancelled())
                {
                    lane.heartbeat(&mut report, runtime, sample, state.governor.policy());
                } else {
                    report["capabilities"] = json!({"backend":model.backend,"preflight_ok":false,"fusion_evaluation_v1":false});
                    if let Some(binding) = state
                        .runtime
                        .as_ref()
                        .and_then(|runtime| runtime.cuda_uuid.as_deref())
                        .and_then(kvalah_fusion::evaluation::cuda_hardware)
                    {
                        report["capabilities"]["evaluation_hardware"] = binding;
                    }
                    report["status"]["eligible"] = json!(false);
                }
            }
            // Backend-specific capabilities can replace compute fields. Compose
            // independent Storage support only after choosing the compute role.
            if self.storage_opt_in.load(Ordering::Acquire) {
                report["capabilities"]["storage_delivery_v1"] = json!(true);
                report["metrics"]["storage_delivery"] = json!(self.storage_delivery.heartbeat());
            }
            report
        };
        let started = Instant::now();
        let value = self
            .remote
            .post("/v2/devices/heartbeat", body, &self.stop)
            .await?;
        if value["ok"] != true {
            return Err(invalid());
        }
        let registration: Registration =
            serde_json::from_value(value["state"].clone()).map_err(|_| invalid())?;
        if matches!(registration, Registration::Revoked) {
            return Err(TransportError::new(Diagnostic::Unknown, "REVOKED"));
        }
        let mut current = self.session.lock().unwrap();
        let active_session = current.as_mut().ok_or_else(invalid)?;
        if active_session.session_id != session.session_id {
            return Err(TransportError::new(
                Diagnostic::SessionSuperseded,
                "SESSION_SUPERSEDED",
            ));
        }
        active_session.state = registration;
        let mut state = self.state.lock().unwrap();
        state.governor.set_online(true);
        if !state.snapshot.connected && state.snapshot.first_heartbeat_at_ms.is_some() {
            state.snapshot.connection_epoch += 1;
            self.remote.data.reset_path();
        }
        let ready = matches!(registration, Registration::Active) && state.runtime_fresh(wall_ms());
        let snapshot = &mut state.snapshot;
        snapshot.connected = true;
        snapshot.ready = ready;
        snapshot.registration = Some(registration);
        snapshot.last_error = None;
        snapshot.retry_at_ms = None;
        snapshot.last_heartbeat_at_ms = Some(wall_ms());
        snapshot.first_heartbeat_at_ms.get_or_insert_with(wall_ms);
        if ready {
            snapshot.first_ready_at_ms.get_or_insert_with(wall_ms);
        }
        sample_latency(&mut snapshot.heartbeat_rtt_ms, started);
        self.remote.data.observe_rtt(started.elapsed());
        Ok(())
    }

    fn traffic_used(&self) -> u64 {
        if wall_ms() / 86_400_000 > self.traffic_day.load(Ordering::Acquire) {
            return 0;
        }
        self.charged_payload_bytes.load(Ordering::Acquire)
    }

    fn traffic_capacity(&self, state: &State) -> u64 {
        state
            .governor
            .traffic_remaining(Some(Network::Lan))
            .min(self.config.capacity.traffic_bytes)
    }

    fn available_transfer(&self) -> u64 {
        self.traffic_capacity(&self.state.lock().unwrap())
            .saturating_sub(self.traffic_used())
    }

    fn allow_transfer(&self, bytes: u64) -> Result<()> {
        self.allow_transfer_buffer(bytes, 0)
    }

    fn allow_transfer_buffer(&self, bytes: u64, buffer_bytes: u64) -> Result<()> {
        self.check_transfer(bytes, buffer_bytes, false, |_| {})
    }

    fn check_transfer(
        &self,
        bytes: u64,
        buffer_bytes: u64,
        signed_storage: bool,
        denied: impl FnOnce(Value),
    ) -> Result<()> {
        let at = self.moment();
        let mut state = self.state.lock().unwrap();
        let budget = self
            .traffic_capacity(&state)
            .saturating_sub(self.traffic_used());
        let decision = if signed_storage {
            state.governor.signed_storage_decision(at, buffer_bytes)
        } else {
            state.governor.transfer_decision(at, buffer_bytes)
        };
        if let Some(reason) = decision.reason.filter(|r| *r != Reason::TrafficCap) {
            let policy = state.governor.policy();
            let reserve = if signed_storage {
                policy.storage_reserve_bytes()
            } else {
                policy.ram_reserve_bytes()
            };
            let age = state
                .sensors
                .ram_observed_at
                .and_then(|t| at.wall_ms.checked_sub(t));
            let ram = state.sensors.ram_available_bytes;
            drop(state);
            denied(
                json!({"reason":reason,"ram_required_bytes":reserve.saturating_add(buffer_bytes),
                "ram_available_bytes":ram,"sample_age_ms":age,"buffer_bytes":buffer_bytes,
                "ram_reserve_bytes":reserve,"signed_storage":signed_storage}),
            );
            return Err(KvalahError::new(
                ErrorCode::Paused,
                format!("transfer policy: {reason:?}; RAM required {} bytes, available {:?}, age_ms {age:?}",
                    reserve.saturating_add(buffer_bytes), ram),
            )
            .into());
        }
        if decision.reason == Some(Reason::TrafficCap) || bytes > budget {
            drop(state);
            denied(json!({"reason":Reason::TrafficCap,"required_bytes":bytes,
                "remaining_bytes":budget,"buffer_bytes":buffer_bytes}));
            return Err(KvalahError::new(
                ErrorCode::TrafficCap,
                format!("transfer quota: required {bytes} bytes, remaining {budget} bytes"),
            )
            .into());
        }
        Ok(())
    }

    async fn authorize_transfer(&self, bytes: u64) -> Result<()> {
        self.allow_transfer(bytes)?;
        let now = wall_ms();
        let limit = self.traffic_capacity(&self.state.lock().unwrap());
        let used = self
            .store
            .charge_transfer(bytes, Timestamp::try_from(now)?, limit)
            .await?;
        self.record_transfer_usage(used, now);
        Ok(())
    }

    fn record_transfer_usage(&self, used: u64, at: u64) {
        self.charged_payload_bytes.store(used, Ordering::Release);
        self.traffic_day.store(at / 86_400_000, Ordering::Release);
    }
}

fn sample_latency(value: &mut VecDeque<f64>, started: Instant) {
    if value.len() >= 128 {
        value.pop_front();
    }
    value.push_back(started.elapsed().as_secs_f64() * 1000.0);
}
