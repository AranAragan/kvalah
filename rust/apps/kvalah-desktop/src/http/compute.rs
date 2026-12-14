//! Native Desktop bridge to the experimental HTTPS Coordinator.
mod composition;
mod datasets;
mod evaluation;
mod expert_admin;
mod fusion_admin;
mod fusion_builder;
mod fusion_generation;
mod host;
mod mlx_conversion;
mod mlx_preflight;
mod model_assets;
mod native_holdout;
pub(super) mod node_profile;
mod onboarding;
mod participation;
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) mod physical;
mod preparation;
pub(super) mod profile_plan;
pub(super) mod registered;
mod reports;
mod smoke;
mod transfer;
pub(crate) use transfer::TransferIdentity;
#[cfg(windows)]
mod windows_preflight;

use super::{ApiError, ApiResult, App, Body, body, clock, id, ok, query};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hyper::{Method, Request, Response, StatusCode, body::Incoming};
use kvalah_coordinator::{
    Coordinator, EvaluationRequest, ExperimentPlan, LabIdentity, TrainingRequest, system_clock,
};
use kvalah_core::{DeviceId, ExperimentId, KvalahError, Sha256Digest, Timestamp};
use kvalah_fusion::{
    composition::{ExpertRef, Loop, Recipe, Router, Routing},
    registry::{Base, CursorMode, Fork, SpecInput, Status, Training},
};
use kvalah_governor::{Policy, Profile as GovernorProfile, Resources};
use kvalah_scheduler::RoundContract;
use kvalah_security::SyntheticSecretStore;
use kvalah_storage::{Backend, Directory, Profile};
use kvalah_transport::{Limits, server::LocalServer};
use kvalah_worker::{Config as WorkerConfig, Enrollment, Keys, TransferMode, Worker};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{io, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Mutex, Semaphore, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const FIXTURE: &str = "compute-rust-fixture.json";
const CONFIG: &str = "compute-rust-desktop.json";

fn action_binding(app: &App, state: &Inner) -> ApiResult<Value> {
    let preferences = &state.preferences;
    let bytes = serde_json::to_vec(&(
        preferences.enabled,
        &preferences.participation,
        preferences.policy.revision,
    ))
    .map_err(|_| ApiError::internal())?;
    Ok(json!({
        "epoch":app.epoch,
        "connection_epoch":state.worker.as_ref().map(|worker| worker.runtime.snapshot().connection_epoch),
        "revision":kvalah_protocol::hash::sha256(&bytes),
    }))
}

fn verify_action_binding(app: &App, state: &Inner, input: &Value) -> ApiResult<()> {
    if app.registered_workspace
        && let Some(expected) = input.get("expected_control")
        && action_binding(app, state)? != *expected
    {
        return Err(ApiError::blocked("PROFILE_CONTROL_CHANGED"));
    }
    Ok(())
}
const STORE: &str = "compute-rust-lab";
const WORKER_STORE: &str = "compute-rust-worker";

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Preferences {
    #[serde(skip_serializing_if = "original_preferences")]
    format_version: u8,
    enabled: bool,
    fusion: bool,
    policy: Policy,
    participation: participation::Participation,
    setup: preparation::Setup,
}

fn original_preferences(version: &u8) -> bool {
    *version == 1
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            format_version: 1,
            enabled: false,
            fusion: false,
            policy: host::platform_default_policy(),
            participation: participation::Participation::default(),
            setup: preparation::Setup::default(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    format: String,
    project: String,
    signer: String,
    cert: String,
    key: String,
    #[serde(default)]
    worker: Option<WorkerFixture>,
    #[serde(default)]
    fusion_generation: Option<fusion_generation::Fixture>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerFixture {
    device: DeviceId,
    signer: String,
    python: PathBuf,
    #[serde(default)]
    sensors: Option<kvalah_governor::Sensors>,
    #[serde(default)]
    model_dir: Option<PathBuf>,
    #[serde(default)]
    model_assets: Option<PathBuf>,
}

#[derive(Deserialize)]
struct ForkRequest {
    id: String,
    version: Option<u64>,
    key: String,
    name: String,
    #[serde(default)]
    cursor_mode: CursorMode,
    #[serde(default)]
    training: serde_json::Map<String, Value>,
}

#[derive(Deserialize)]
struct AssemblyRequest {
    base: Base,
    experts: Vec<ExpertRef>,
    #[serde(default)]
    router: RouterInput,
    #[serde(default, rename = "loop")]
    loop_config: LoopInput,
}

#[derive(Default, Deserialize)]
struct RouterInput {
    mode: Option<Routing>,
    top_k: Option<usize>,
    sha256: Option<Sha256Digest>,
}

#[derive(Default, Deserialize)]
struct LoopInput {
    start: Option<u64>,
    end: Option<u64>,
    passes: Option<u64>,
    sha256: Option<Sha256Digest>,
}

impl From<AssemblyRequest> for Recipe {
    fn from(input: AssemblyRequest) -> Self {
        Self {
            base: input.base,
            experts: input.experts,
            router: Router {
                mode: input.router.mode.unwrap_or(Routing::Token),
                top_k: input.router.top_k.unwrap_or(1),
                sha256: input.router.sha256,
            },
            loop_config: Loop {
                start: input.loop_config.start.unwrap_or(0),
                end: input.loop_config.end.unwrap_or(0),
                passes: input.loop_config.passes.unwrap_or(1),
                sha256: input.loop_config.sha256,
            },
        }
    }
}

async fn fork_expert(coordinator: &Coordinator, request: ForkRequest) -> ApiResult<Value> {
    let registry = coordinator.desktop_experts();
    let source = registry
        .get(request.id.clone(), request.version)
        .await
        .map_err(bridge_error)?;
    let mut training =
        serde_json::to_value(&source.spec.training).map_err(|_| ApiError::internal())?;
    training
        .as_object_mut()
        .ok_or_else(ApiError::internal)?
        .extend(request.training);
    let training: Training = decode(training)?;
    let id = id()?;
    let now = Timestamp::try_from(clock()).map_err(bridge_error)?;
    let expert = if source.checkpoint.is_some() {
        registry
            .fork(
                Fork {
                    id,
                    source_id: request.id,
                    source_version: source.version,
                    key: request.key,
                    name: request.name,
                    training: Some(training),
                    mode: request.cursor_mode,
                },
                now,
            )
            .await
    } else {
        let mut spec: SpecInput =
            decode(serde_json::to_value(source.spec).map_err(|_| ApiError::internal())?)?;
        spec.key = request.key;
        spec.name = request.name;
        spec.training = training;
        registry.register(id, spec, now).await
    }
    .map_err(bridge_error)?;
    serde_json::to_value(expert).map_err(|_| ApiError::internal())
}

struct LocalWorker {
    runtime: Arc<Worker>,
    task: JoinHandle<kvalah_worker::Result<()>>,
}

impl LocalWorker {
    async fn stop(self) -> io::Result<()> {
        self.runtime.stop();
        self.task
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        self.runtime.close().await.map_err(io::Error::other)
    }
}

struct Lab {
    coordinator: Arc<Coordinator>,
    stop: CancellationToken,
    task: JoinHandle<io::Result<()>>,
    endpoint: String,
    fingerprint: String,
    project: String,
    bind_ip: std::net::Ipv4Addr,
    port: u16,
    fusion_generation: Option<fusion_generation::Fixture>,
    generator: Arc<Semaphore>,
    smoke_gate: Arc<Semaphore>,
    compositions: Arc<composition::Manager>,
    generation_ledger: Arc<std::sync::Mutex<kvalah_governor::Ledger>>,
}

impl Lab {
    async fn stop(self) -> io::Result<()> {
        self.coordinator.stop();
        self.stop.cancel();
        let _generation = self.generator.acquire().await.map_err(io::Error::other)?;
        self.task.await.map_err(io::Error::other)?
    }

    fn active(&self) -> bool {
        self.coordinator.ready() && !self.task.is_finished()
    }
}

struct Inner {
    preferences: Preferences,
    lab: Option<Lab>,
    worker: Option<LocalWorker>,
    worker_stop: Option<watch::Receiver<Option<bool>>>,
    setup_job: Option<onboarding::Job>,
    mlx_probe: Option<(CancellationToken, watch::Receiver<bool>)>,
    pairing: Option<CancellationToken>,
    pairing_generation: u64,
}

impl Inner {
    fn invalidate_pairing(&mut self) {
        if let Some(stop) = self.pairing.take() {
            stop.cancel();
        }
        self.pairing_generation = self.pairing_generation.wrapping_add(1);
    }
    fn cancel_setup(&mut self) {
        if let Some(job) = &self.setup_job {
            job.stop.cancel();
        }
    }
    async fn stop_worker(&mut self) -> io::Result<()> {
        Self::wait_worker(self.begin_worker_stop()).await?;
        self.worker_stop = None;
        Ok(())
    }

    fn begin_worker_stop(&mut self) -> Option<watch::Receiver<Option<bool>>> {
        if let Some(worker) = self.worker.take() {
            worker.runtime.enable_locally(false);
            worker.runtime.stop();
            let (done, pending) = watch::channel(None);
            tokio::spawn(async move {
                done.send_replace(Some(worker.stop().await.is_ok()));
            });
            self.worker_stop = Some(pending);
        }
        self.worker_stop.clone()
    }

    async fn wait_worker(pending: Option<watch::Receiver<Option<bool>>>) -> io::Result<()> {
        if let Some(mut pending) = pending {
            let result = pending
                .wait_for(Option::is_some)
                .await
                .map_err(io::Error::other)?;
            if *result != Some(true) {
                return Err(io::Error::other("Previous Worker did not confirm shutdown"));
            }
        }
        Ok(())
    }

    async fn stop_lab(&mut self) -> io::Result<()> {
        self.invalidate_pairing();
        self.cancel_setup();
        self.cancel_mlx_probe();
        self.stop_worker().await?;
        if let Some(lab) = self.lab.take() {
            lab.stop().await?;
        }
        Ok(())
    }

    fn cancel_mlx_probe(&self) {
        if let Some((stop, _)) = &self.mlx_probe {
            stop.cancel();
        }
    }
}

pub struct DesktopCompute {
    offload_observer: std::sync::Mutex<Option<(std::time::Instant, kvalah_governor::Governor)>>,
    local_session: kvalah_governor::interactive::LocalSession,
    // No production issuer. Only a trusted, in-process host can install a capability.
    interactive: Option<kvalah_governor::interactive::Grant>,
    inner: Mutex<Inner>,
    fixture_mode: bool,
    transfer_identity: Option<TransferIdentity>,
}

fn bridge_error(error: KvalahError) -> ApiError {
    let code = error.code;
    ApiError {
        code: Some(code.name()),
        detail: Some(error.message),
        ..ApiError::new(
            StatusCode::from_u16(code.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            "srv.internal",
        )
    }
}

fn error(status: StatusCode, code: &'static str, detail: &'static str) -> ApiError {
    ApiError {
        code: Some(code),
        detail: Some(detail.to_owned()),
        ..ApiError::new(status, "srv.notFound")
    }
}

fn invalid() -> ApiError {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_SCHEMA",
        "Invalid native Compute request",
    )
}

fn disabled() -> ApiError {
    error(
        StatusCode::CONFLICT,
        "DISABLED",
        "Kvalah Compute is switched off",
    )
}

fn unavailable() -> ApiError {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "UNAVAILABLE",
        "Provision the isolated native Compute laboratory before enabling this operation",
    )
}

fn blocked() -> ApiError {
    error(
        StatusCode::NOT_IMPLEMENTED,
        "NATIVE_COMPUTE_ROUTE_PENDING",
        "This Compute operation is pending in the native Desktop backend",
    )
}

fn decode<T: DeserializeOwned>(value: Value) -> ApiResult<T> {
    serde_json::from_value(value).map_err(|_| invalid())
}

fn string<'a>(value: &'a Value, key: &str) -> ApiResult<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(invalid)
}

fn experiment(value: &Value) -> ApiResult<ExperimentId> {
    string(value, "id")?.parse().map_err(bridge_error)
}

fn device(value: &Value) -> ApiResult<DeviceId> {
    string(value, "device")
        .or_else(|_| string(value, "id"))?
        .parse()
        .map_err(bridge_error)
}

fn digest(value: &Value, key: &str) -> ApiResult<Sha256Digest> {
    string(value, key)?.parse().map_err(bridge_error)
}

fn pairing_uri(lab: &Lab, code: &str) -> String {
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("e", &lab.endpoint)
        .append_pair("fp", &lab.fingerprint.replace(':', ""))
        .append_pair("c", code)
        .finish();
    format!("kvalah-compute://pair?{form}")
}

fn minute(value: &Value) -> ApiResult<u16> {
    let digits = value
        .as_str()
        .filter(|hour| hour.len() == 5)
        .ok_or_else(invalid)?;
    let (hours, minutes) = digits.split_once(':').ok_or_else(invalid)?;
    if hours.len() != 2
        || minutes.len() != 2
        || !hours
            .bytes()
            .chain(minutes.bytes())
            .all(|digit| digit.is_ascii_digit())
    {
        return Err(invalid());
    }
    let hours = hours.parse::<u16>().map_err(|_| invalid())?;
    let minutes = minutes.parse::<u16>().map_err(|_| invalid())?;
    if hours >= 24 || minutes >= 60 {
        return Err(invalid());
    }
    Ok(hours * 60 + minutes)
}

fn apply_preset(policy: &mut Policy, id: &str) -> Option<()> {
    let (percent, profile) = match id {
        "gentle" => (10, GovernorProfile::Gentle),
        "balanced" => (25, GovernorProfile::Custom),
        "productive" => (50, GovernorProfile::Custom),
        _ => return None,
    };
    policy.cpu_target_pct = percent;
    policy.gpu_target_pct = percent;
    policy.profile = if policy.daily_hours > 12.0 {
        GovernorProfile::Full
    } else {
        profile
    };
    Some(())
}

fn active_preset(policy: &Policy) -> Option<&'static str> {
    ["gentle", "balanced", "productive"].into_iter().find(|id| {
        let mut canonical = Policy {
            revision: policy.revision,
            daily_hours: policy.daily_hours,
            extended_hours: policy.extended_hours,
            ..host::platform_default_policy()
        };
        apply_preset(&mut canonical, id).expect("known preset");
        canonical == *policy
    })
}

fn next_policy(policy: &Policy, route: &str, input: &Value) -> ApiResult<Policy> {
    let revision = input["revision"].as_u64().ok_or_else(invalid)?;
    if revision != u64::from(policy.revision) {
        return Err(error(
            StatusCode::CONFLICT,
            "STALE",
            "Native Compute policy revision changed",
        ));
    }
    let mut value = serde_json::to_value(policy).map_err(|_| ApiError::internal())?;
    if route == "policy/preset" {
        let mut preset = policy.clone();
        apply_preset(&mut preset, input["id"].as_str().ok_or_else(invalid)?).ok_or_else(invalid)?;
        value = serde_json::to_value(preset).map_err(|_| ApiError::internal())?;
    } else {
        let patch = input["policy"].as_object().ok_or_else(invalid)?;
        for (name, patch) in patch {
            match name.as_str() {
                "quiet_hours" if patch.is_object() => {
                    let enabled = patch["enabled"].as_bool().ok_or_else(invalid)?;
                    value[name] = if enabled {
                        json!([minute(&patch["from"])?, minute(&patch["to"])?])
                    } else {
                        Value::Null
                    };
                }
                "activity_mode" => {
                    value["strict_activity"] = json!(match patch.as_str() {
                        Some("strict") => true,
                        Some("cooperative") => false,
                        _ => return Err(invalid()),
                    });
                }
                "revision" => return Err(invalid()),
                "storage_free_ram_mib" => value[name] = patch.clone(),
                _ if value.get(name).is_some() => value[name] = patch.clone(),
                _ => return Err(invalid()),
            }
        }
        if !patch.contains_key("storage_free_ram_mib")
            && value["min_free_ram_gib"].as_f64() != Some(policy.min_free_ram_gib)
        {
            value["storage_free_ram_mib"] = Value::Null;
        }
    }
    let mut next: Policy = decode(value)?;
    next.revision = next.revision.checked_add(1).ok_or_else(invalid)?;
    next.validate().map_err(bridge_error)?;
    Ok(next)
}

impl DesktopCompute {
    pub(super) async fn check_offload_admission(&self, app: &App) -> ApiResult<()> {
        let prefs = self.inner.lock().await.preferences.clone();
        preparation::offload_admission(self, app, &prefs)
    }

    pub(super) async fn research_view(&self, app: &App) -> Value {
        let state = self.inner.lock().await;
        let observed = state
            .worker
            .as_ref()
            .map(|worker| worker.runtime.research_observation());
        let participation = &state.preferences.participation;
        let active = observed.as_ref().and_then(|sample| {
            let id = sample.compute.assignment.as_deref()?;
            (sample.compute.phase != "IDLE").then(|| {
                json!({
                    "id":id,"progress":null,
                    "paused":participation.paused || !participation.has_consent()
                        || sample.compute.phase == "PAUSED",
                })
            })
        });
        let language = app.language();
        let labels = [
            "widget",
            "stage",
            "progress",
            "time",
            "pause",
            "resume",
            "paused",
            "celebrate",
            "busy",
            "idle",
            "count",
            "houses",
            "complete",
            "error",
            "unknown",
            "disconnected",
            "failed",
            "cancelled",
        ]
        .into_iter()
        .map(|key| {
            let name = format!("ustar.{key}");
            (key.to_owned(), json!(app.i18n.get(&language, &name)))
        })
        .collect::<serde_json::Map<String, Value>>();
        let host = kvalah_platform::host_activity();
        let at = clock();
        json!({"epoch":app.epoch,"observed_at":at,"available":observed.is_some(),
            "connected":observed.as_ref().is_some_and(|sample|sample.connected),
            "on_ac":host.on_battery.status(at, 2000)=="measured" && host.on_battery.value()==Some(false),
            "tasks":active.into_iter().collect::<Vec<_>>(),
            "terminals":observed.map(|sample|sample.terminals).unwrap_or_default(),
            "language":language,"labels":labels})
    }

    pub(super) fn evaluation_preview(&self) -> bool {
        self.transfer_identity
            .as_ref()
            .is_some_and(|identity| identity.evaluation_preview)
    }

    pub(super) fn storage_product(&self) -> bool {
        self.transfer_identity.is_some()
    }

    pub async fn published_chat_models(&self, app: &App) -> Vec<Value> {
        let state = self.inner.lock().await;
        if !state.preferences.enabled || !state.preferences.fusion {
            return Vec::new();
        }
        let Some(lab) = state.lab.as_ref().filter(|lab| lab.active()) else {
            return Vec::new();
        };
        let Ok(model) = fusion_generation::model_digest(app, lab, &state.preferences) else {
            return Vec::new();
        };
        let coordinator = lab.coordinator.clone();
        drop(state);
        let Ok(published) = coordinator
            .desktop_open_publication(model, 16, 1 << 20)
            .await
        else {
            return Vec::new();
        };
        let hash = published.composition.hash.to_string();
        vec![
            json!({"name":format!("fusion:{hash}"),"label":format!("Expert Fusion · {}",&hash[..12]),"fusion":true}),
        ]
    }

    pub async fn chat_generation(
        &self,
        app: &App,
        input: Value,
    ) -> ApiResult<fusion_generation::Launch> {
        let state = self.inner.lock().await;
        if !state.preferences.enabled || !state.preferences.fusion {
            return Err(disabled());
        }
        let lab = state
            .lab
            .as_ref()
            .filter(|lab| lab.active())
            .ok_or_else(unavailable)?;
        fusion_generation::launch(app, lab, &state.preferences, input, true).await
    }

    pub fn open(
        profile: &Directory,
        transfer_identity: Option<TransferIdentity>,
    ) -> io::Result<Self> {
        let fixture_mode = transfer_identity.is_none()
            && std::env::var_os("KVALAH_NATIVE_COMPUTE_FIXTURE").is_some_and(|v| v == "1");
        let mut preferences = if fixture_mode || transfer_identity.is_some() {
            match profile.read(CONFIG, 512 << 10).map_err(io::Error::other)? {
                Some(bytes) => serde_json::from_slice::<Preferences>(&bytes)?,
                None => Preferences::default(),
            }
        } else {
            Preferences::default()
        };
        if !matches!(preferences.format_version, 1 | 2) {
            return Err(io::Error::other(
                "unsupported Native Compute preferences version",
            ));
        }
        if transfer_identity
            .as_ref()
            .is_some_and(|identity| identity.evaluation_preview)
        {
            preferences.format_version = 2;
            if preferences.setup.profile_id == preparation::TEST_PROFILE
                && preferences.setup.runtime.is_none()
                && preferences.setup.model.is_none()
            {
                preferences.setup.profile_id = preparation::OFFICIAL_PROFILE.into();
            }
        }
        preferences.policy.validate().map_err(io::Error::other)?;
        Ok(Self {
            inner: Mutex::new(Inner {
                preferences,
                lab: None,
                worker: None,
                worker_stop: None,
                setup_job: None,
                mlx_probe: None,
                pairing: None,
                pairing_generation: 0,
            }),
            offload_observer: Default::default(),
            local_session: Default::default(),
            interactive: None,
            fixture_mode,
            transfer_identity,
        })
    }

    pub(super) async fn memory_reserve(&self) -> u64 {
        let policy = &self.inner.lock().await.preferences.policy;
        (policy.min_free_ram_gib.max(2.0) * (1u64 << 30) as f64).ceil() as u64
    }

    pub(super) async fn workspace_capabilities(&self, registered: bool) -> Value {
        let mut capabilities = json!({
            "chat":true,"agent":true,"local_provider":true,"history":true,
            "enrollment":false,"remote_execution":false,"storage_transfer":false,
            "delivery":false,"evaluation":false,"training":false
        });
        if registered {
            let state = self.inner.lock().await;
            let participation = &state.preferences.participation;
            capabilities["enrollment"] = json!(participation.link.is_some());
            capabilities["storage_transfer"] = json!(true);
            capabilities["delivery"] = json!(self.evaluation_preview());
            capabilities["evaluation"] = json!(self.evaluation_preview());
        }
        capabilities
    }

    pub async fn shutdown(&self) -> io::Result<()> {
        let mut inner = self.inner.lock().await;
        inner.cancel_setup();
        let job = inner.setup_job.take();
        let mlx = inner.mlx_probe.take();
        if let Some((stop, _)) = &mlx {
            stop.cancel();
        }
        let stopped = inner.stop_lab().await;
        drop(inner);
        if let Some(job) = job {
            job.task.await.map_err(io::Error::other)?;
        }
        if let Some((_, mut done)) = mlx {
            done.wait_for(|finished| *finished)
                .await
                .map_err(io::Error::other)?;
        }
        stopped
    }

    fn fixture(&self, app: &App) -> ApiResult<Fixture> {
        if !self.fixture_mode {
            return Err(unavailable());
        }
        let data = app
            .data
            .read(FIXTURE, 32 << 10)
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        let fixture: Fixture = serde_json::from_slice(&data).map_err(|_| invalid())?;
        if fixture.format != "kvalah-desktop-cpu-fixture/1" {
            return Err(invalid());
        }
        Ok(fixture)
    }

    fn save(app: &App, preferences: &Preferences) -> ApiResult<()> {
        let bytes = serde_json::to_vec(preferences).map_err(|_| ApiError::internal())?;
        if bytes.len() > 512 << 10 {
            return Err(participation::domain(
                kvalah_core::ErrorCode::TooLarge,
                "Compute settings exceed the local profile limit",
            ));
        }
        app.data
            .replace(CONFIG, &bytes)
            .map_err(|_| ApiError::internal())
    }

    async fn start(
        &self,
        app: &Arc<App>,
        preferences: &Preferences,
        input: &Value,
    ) -> ApiResult<Lab> {
        let fixture = self.fixture(app)?;
        let bind = match input.get("bind_ip") {
            Some(value) if value == "auto" => kvalah_inference::lan::active_interfaces()
                .await
                .map_err(|_| unavailable())?
                .into_iter()
                .map(|interface| interface.address)
                .find(std::net::Ipv4Addr::is_private)
                .ok_or_else(unavailable)?,
            Some(value) => value
                .as_str()
                .and_then(|ip| ip.parse::<std::net::Ipv4Addr>().ok())
                .ok_or_else(invalid)?,
            None => std::net::Ipv4Addr::LOCALHOST,
        };
        if !bind.is_loopback() && !bind.is_private() {
            return Err(error(
                StatusCode::FORBIDDEN,
                "FORBIDDEN_SCOPE",
                "Choose a local loopback or private IPv4 Coordinator address",
            ));
        }
        let port = match input.get("port") {
            None => 8765,
            Some(value) => value
                .as_u64()
                .filter(|p| *p == 0 || (1024..=65535).contains(p))
                .ok_or_else(invalid)? as u16,
        };
        let identity = LabIdentity::from_pkcs8(fixture.project.clone(), &fixture.signer)
            .map_err(bridge_error)?;
        let cert = STANDARD.decode(fixture.cert).map_err(|_| invalid())?;
        let key = STANDARD.decode(fixture.key).map_err(|_| invalid())?;
        let fingerprint = Sha256::digest(&cert)
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect::<Vec<_>>()
            .join(":");
        let listener = TcpListener::bind((bind, port))
            .await
            .map_err(|_| unavailable())?;
        let cert = CertificateDer::from(cert);
        let key = PrivatePkcs8KeyDer::from(key).into();
        let limits = Limits {
            max_headers: 40,
            read: Duration::from_secs(60),
            response: Duration::from_secs(10),
            ..Limits::default()
        };
        let mut server = if bind.is_private() {
            LocalServer::new_private_coordinator(listener, cert, key, limits)
        } else {
            LocalServer::new(listener, cert, key, limits)
        }
        .map_err(|_| invalid())?
        .with_header_timeout(Duration::from_secs(8))
        .map_err(|_| invalid())?;
        if let Some(bits) = input.get("data_path_bps") {
            use kvalah_transport::traffic::{Pacing, TrafficController};
            server = server.with_traffic(
                TrafficController::new(bits.as_u64().ok_or_else(invalid)?, Pacing::Adaptive)
                    .map_err(|_| invalid())?,
            );
        }
        let address = server.address().map_err(|_| unavailable())?;
        let path = app.profile.join(STORE);
        let profile = if path.try_exists().map_err(|_| unavailable())? {
            app.data.child(STORE, false).map_err(bridge_error)?;
            Profile::open(&path)
        } else {
            Profile::create(&path, Backend::Rust)
        }
        .map_err(bridge_error)?;
        let coordinator = Coordinator::open(profile, identity, system_clock())
            .await
            .map_err(bridge_error)?;
        coordinator.enable_desktop_smoke();
        if preferences.fusion {
            coordinator
                .enable_fusion_evaluation()
                .await
                .map_err(bridge_error)?;
            coordinator
                .enable_fusion_training()
                .await
                .map_err(bridge_error)?;
        }
        let stop = app.shutdown.child_token();
        let smoke_gate = Arc::new(Semaphore::new(1));
        let compositions = Arc::new(composition::Manager::default());
        let task = tokio::spawn({
            let coordinator = coordinator.clone();
            let stop = stop.clone();
            let smoke_gate = smoke_gate.clone();
            let manager = compositions.clone();
            let app = Arc::downgrade(app);
            async move {
                let serve = async {
                    let result = coordinator.clone().serve(server, stop.clone()).await;
                    stop.cancel();
                    result
                };
                tokio::join!(
                    serve,
                    smoke::supervise(app.clone(), coordinator.clone(), smoke_gate, stop.clone()),
                    composition::supervise(app, coordinator.clone(), manager, stop.clone()),
                )
                .0
            }
        });
        Ok(Lab {
            coordinator,
            stop,
            task,
            endpoint: format!("https://{address}"),
            fingerprint,
            project: fixture.project,
            port: address.port(),
            bind_ip: bind,
            fusion_generation: fixture.fusion_generation,
            generator: Arc::new(Semaphore::new(1)),
            smoke_gate,
            compositions,
            generation_ledger: Arc::default(),
        })
    }

    async fn join_shadow_worker(&self, app: &App, state: &mut Inner) -> ApiResult<()> {
        if state
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.task.is_finished())
        {
            return Ok(());
        }
        state.stop_worker().await.map_err(|_| unavailable())?;
        let lab = state
            .lab
            .as_ref()
            .filter(|lab| lab.active())
            .ok_or_else(unavailable)?;
        let fixture = self.fixture(app)?.worker.ok_or_else(unavailable)?;
        if !fixture.python.is_absolute() || !fixture.python.is_file() {
            return Err(unavailable());
        }
        let keys: Keys = Arc::new(
            SyntheticSecretStore::from_pkcs8_b64(fixture.device.clone(), &fixture.signer)
                .map_err(bridge_error)?,
        );
        let python_root = app
            .public
            .parent()
            .ok_or_else(unavailable)?
            .join("compute")
            .join("python")
            .canonicalize()
            .map_err(|_| unavailable())?;
        let profile_path = app.profile.join(WORKER_STORE);
        let exists = profile_path.try_exists().map_err(|_| unavailable())?;
        let profile = if exists {
            app.data.child(WORKER_STORE, false).map_err(bridge_error)?;
            Profile::open(&profile_path).map_err(bridge_error)?
        } else {
            Profile::create(&profile_path, Backend::Rust).map_err(bridge_error)?
        };
        let config = WorkerConfig {
            python: fixture.python,
            python_root,
            app_version: app.version.clone(),
            policy: state.preferences.policy.clone(),
            capacity: Resources {
                cpu_millicores: 1000,
                traffic_bytes: 1 << 30,
                transfers: 1,
                ..Resources::default()
            },
            disk_available_bytes: 0,
            fusion_opt_in: false,
            fusion_model: None,
            evaluation_model: None,
            evaluation_delivery_opt_in: false,
            storage_opt_in: false,
            data_path_bps: None,
            transfer_mode: TransferMode::Auto,
            unix_guard: if cfg!(unix) {
                Some(std::env::current_exe().map_err(|_| unavailable())?)
            } else {
                None
            },
        };
        let stored = app
            .data
            .child(WORKER_STORE, false)
            .map_err(bridge_error)?
            .read("worker-enrollment.json", 4096)
            .map_err(bridge_error)?;
        let runtime=if let Some(stored)=stored{
            let stored:Enrollment=serde_json::from_slice(&stored).map_err(|_|invalid())?;
            if stored.origin.trim_end_matches('/')!=lab.endpoint||!stored.pin.replace(':',"").eq_ignore_ascii_case(&lab.fingerprint.replace(':',""))
                ||stored.device!=fixture.device||stored.project!=lab.project||stored.key_digest!=keys.identity().digest(){
                return Err(error(StatusCode::CONFLICT,"NATIVE_WORKER_ENROLLMENT_MISMATCH","The stored laboratory Worker enrollment belongs to a different endpoint or identity"));
            }
            Worker::reopen(profile,config,keys).await
        }else{
            let alias="Native Desktop fixture";
            let invite=lab.coordinator.create_pairing(Some(alias)).await.map_err(bridge_error)?;
            let code=invite["code"].as_str().ok_or_else(ApiError::internal)?;
            Worker::pair(profile,config,fixture.device,keys,&pairing_uri(lab,code),alias).await
        }.map_err(|worker_error|ApiError {
            detail:Some(format!("Native Worker: {}",worker_error.code())),..unavailable()
        })?;
        // Observe enrollment, heartbeats and the authenticated mock probe only.
        // The per-job Worker admission is not yet wired to the Desktop ownership fence.
        runtime.enable_locally(false);
        let task = tokio::spawn({
            let runtime = runtime.clone();
            async move { runtime.run().await }
        });
        state.worker = Some(LocalWorker { runtime, task });
        Ok(())
    }

    pub async fn handle(
        &self,
        app: &Arc<App>,
        req: Request<Incoming>,
    ) -> ApiResult<Response<Body>> {
        let path = req.uri().path().to_owned();
        let method = req.method().clone();
        if path == "/api/compute" && method == Method::GET {
            return Ok(ok(
                json!({"connected":false,"socket":null,"error":"Native legacy Offload integration is pending","backend":"rust","offload":"unavailable"}),
            ));
        }
        let Some(route) = path
            .strip_prefix("/api/compute/v2/")
            .or_else(|| path.strip_prefix("/api/compute/"))
        else {
            return Err(blocked());
        };
        let after = query(req.uri(), "after")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let input = if method == Method::POST {
            body(req).await?
        } else {
            json!({"after":after})
        };
        if self.transfer_identity.is_some() {
            match (method.clone(), route) {
                (Method::GET, "state" | "diagnostics" | "events")
                | (
                    Method::POST,
                    "feature" | "link/pair" | "onboarding/join" | "link/refresh" | "link/forget"
                    | "consent/accept" | "consent/revoke" | "participation" | "pause" | "resume"
                    | "policy" | "policy/preset",
                ) => (),
                (Method::GET, "onboarding/detect") if self.evaluation_preview() => (),
                (Method::POST, "fusion-feature")
                    if self.training_lab() && !app.registered_workspace => {}
                (Method::POST, "fusion/memory-preflight" | "fusion/memory-preflight/cancel")
                    if self.training_lab()
                        && !app.registered_workspace
                        && input
                            .get("request")
                            .unwrap_or(&input)
                            .get("device_id")
                            .is_none() => {}
                (
                    Method::POST,
                    "profile"
                    | "runtime"
                    | "model"
                    | "model/provenance"
                    | "model/local-conversion"
                    | "evaluation/profile",
                ) if self.evaluation_preview() => (),
                _ => return Err(blocked()),
            }
        }
        if app.registered_workspace
            && method == Method::POST
            && matches!(route, "link/pair" | "onboarding/join" | "link/forget")
        {
            return Err(ApiError::blocked(
                "PROFILE_AUTHORITY_CHANGE_REQUIRES_LEGACY",
            ));
        }
        if method == Method::POST {
            match route {
                "link/pair" | "onboarding/join" => {
                    return self.pair_worker(app, route, input).await.map(ok);
                }
                "link/refresh" => return self.refresh_worker(app, &input).await.map(ok),
                _ => (),
            }
        }
        let mut state = self.inner.lock().await;
        if method == Method::POST {
            verify_action_binding(app, &state, &input)?;
        }
        if app.registered_workspace
            && method == Method::POST
            && let Some(expected) = input.get("expected_link")
        {
            let actual = state.preferences.participation.link.as_ref().map(|link| {
                json!({"device_id":link.device_id,"project_id":link.project_id,
                    "fingerprint":link.fingerprint,"endpoint":link.endpoint})
            });
            if actual.as_ref() != Some(expected) {
                return Err(ApiError::blocked("PROFILE_AUTHORITY_CHANGED"));
            }
        }
        if app.registered_workspace
            && method == Method::POST
            && let Some(expected) = input.get("expected_consent")
            && state.preferences.participation.consent_view()["current"] != *expected
        {
            return Err(ApiError::blocked("PROFILE_CONSENT_CHANGED"));
        }
        let value = match (&method, route) {
            (&Method::GET, "state") => return self.snapshot(app, &state).await.map(ok),
            (&Method::POST, "feature") => {
                let enabled = input["enabled"].as_bool().ok_or_else(invalid)?;
                if self.transfer_identity.is_some() {
                    let mut prefs = state.preferences.clone();
                    prefs.enabled = enabled;
                    Self::save(app, &prefs)?;
                    state.preferences = prefs;
                    if !enabled {
                        state.invalidate_pairing();
                        state.begin_worker_stop();
                    } else {
                        drop(state);
                        drop(self.reconcile_storage(app).await?);
                    }
                    return Ok(ok(json!({"feature_enabled":enabled})));
                }
                if !enabled && !self.fixture_mode && self.transfer_identity.is_none() {
                    return Ok(ok(json!({"feature_enabled":false})));
                }
                if enabled && self.transfer_identity.is_none() {
                    self.fixture(app)?;
                } else if !enabled {
                    state.stop_lab().await.map_err(|_| unavailable())?;
                }
                let mut prefs = state.preferences.clone();
                prefs.enabled = enabled;
                Self::save(app, &prefs)?;
                state.preferences = prefs;
                json!({"feature_enabled":enabled})
            }
            _ if !state.preferences.enabled => return Err(disabled()),
            (
                &Method::POST,
                "consent/accept" | "consent/revoke" | "link/forget" | "participation" | "pause"
                | "resume",
            ) => {
                state.invalidate_pairing();
                if matches!(route, "pause" | "consent/revoke" | "link/forget") {
                    state.cancel_mlx_probe();
                }
                if self
                    .participation_action(app, &mut state, route, input)
                    .await?
                {
                    self.start_onboarding(app, &mut state)?;
                }
                if self.transfer_identity.is_some() {
                    drop(state);
                    let state = self.reconcile_storage(app).await?;
                    return self.snapshot(app, &state).await.map(ok);
                }
                return self.snapshot(app, &state).await.map(ok);
            }
            (&Method::GET, "onboarding/detect") => self.detect(app, &state.preferences)?,
            (&Method::POST, "onboarding/cancel" | "onboarding/download" | "onboarding/retry") => {
                self.onboarding_action(app, &mut state, route, &input)?;
                if route == "onboarding/cancel"
                    && let Some(job) = state.setup_job.take()
                {
                    drop(state);
                    job.task.await.map_err(|_| unavailable())?;
                    state = self.inner.lock().await;
                }
                return self.snapshot(app, &state).await.map(ok);
            }
            (
                &Method::POST,
                "runtime"
                | "profile"
                | "model"
                | "model/provenance"
                | "preflight"
                | "model/local-conversion"
                | "evaluation/profile",
            ) => {
                if state.mlx_probe.is_some() {
                    return Err(participation::domain(
                        kvalah_core::ErrorCode::Conflict,
                        "Cancel the active memory preflight before replacing its settings",
                    ));
                }
                self.configure(app, &mut state, route, input).await?;
                return self.snapshot(app, &state).await.map(ok);
            }
            (&Method::POST, "lab/import-mlx-conversion") => {
                let lab = state
                    .lab
                    .as_ref()
                    .filter(|lab| lab.active())
                    .ok_or_else(unavailable)?;
                mlx_conversion::register(app, &state, lab, input).await?
            }
            (
                &Method::POST,
                "lab/import-dataset"
                | "lab/experiment/evaluate-test"
                | "lab/export-peft"
                | "lab/report",
            ) => {
                let coordinator = state
                    .lab
                    .as_ref()
                    .filter(|lab| lab.active())
                    .ok_or_else(unavailable)?
                    .coordinator
                    .clone();
                let preferences = state.preferences.clone();
                drop(state);
                match route {
                    "lab/import-dataset" => {
                        datasets::import(app, &preferences, &coordinator, input).await?
                    }
                    "lab/experiment/evaluate-test" => {
                        evaluation::evaluate_test(app, &preferences, &coordinator, input).await?
                    }
                    "lab/export-peft" => {
                        evaluation::export(app, &preferences, &coordinator, input).await?
                    }
                    _ => reports::export(&coordinator, input).await?,
                }
            }
            (&Method::POST, "legacy/import") => {
                drop(state);
                reports::legacy_import(app, input).await?
            }
            (&Method::POST, "lab/smoke-readiness" | "lab/smoke-start") => {
                let lab = state
                    .lab
                    .as_ref()
                    .filter(|lab| lab.active())
                    .ok_or_else(unavailable)?;
                let coordinator = lab.coordinator.clone();
                let preferences = state.preferences.clone();
                let gate = lab.smoke_gate.clone();
                let stop = lab.stop.child_token();
                let project = lab.project.clone();
                drop(state);
                if route == "lab/smoke-start" {
                    let _permit = tokio::select! {
                        _=stop.cancelled()=>return Err(unavailable()),
                        permit=gate.acquire()=>permit.map_err(|_|unavailable())?,
                    };
                    smoke::start(app, &preferences, &coordinator, &project, stop, input).await?
                } else {
                    let ids = input
                        .get("ids")
                        .filter(|ids| !ids.is_null())
                        .cloned()
                        .map(decode)
                        .transpose()?;
                    smoke::readiness(&coordinator, &preferences, ids).await?
                }
            }
            (&Method::POST, "verify-report") => {
                let path: PathBuf = decode(input["file"].clone())?;
                drop(state);
                tokio::task::spawn_blocking(move || reports::verify(&path))
                    .await
                    .map_err(|_| unavailable())??
            }
            (&Method::POST, "lab/register-model") => {
                let lab = state
                    .lab
                    .as_ref()
                    .filter(|lab| lab.active())
                    .ok_or_else(unavailable)?;
                let setup = &state.preferences.setup;
                if let Some(device_id) = input["device_id"].as_str() {
                    lab.coordinator
                        .desktop_register_device_variant(
                            device_id.parse().map_err(bridge_error)?,
                            setup.profile_id.clone(),
                            string(&input, "variant_id")?.into(),
                        )
                        .await
                        .map_err(bridge_error)?
                } else {
                    let model = setup
                        .model
                        .as_ref()
                        .filter(|m| m.architecture_ok)
                        .ok_or_else(|| {
                            participation::domain(
                                kvalah_core::ErrorCode::ModelRequired,
                                "Verify a compatible local model first",
                            )
                        })?;
                    if input["variant_id"]
                        .as_str()
                        .is_some_and(|id| id != model.variant_id)
                    {
                        return Err(invalid());
                    }
                    let ctx = preparation::LocalContext::new(self, app, &state.preferences)?;
                    let verified = preparation::verify_model(
                        ctx,
                        setup,
                        model.model_dir.clone(),
                        Some(&model.variant_id),
                        app.shutdown.child_token(),
                    )
                    .await?;
                    if verified.files_digest != model.files_digest || !verified.architecture_ok {
                        return Err(participation::domain(
                            kvalah_core::ErrorCode::HashMismatch,
                            "Model changed since it was inspected",
                        ));
                    }
                    let synthetic_cpu = self.fixture_mode
                        && setup.profile_id == preparation::TEST_PROFILE
                        && model.variant_id == "cpu-test";
                    lab.coordinator.desktop_register_variant(setup.profile_id.clone(),model.variant_id.clone(),model.files_digest,
                        if synthetic_cpu {"verified".into()}else{model.provenance.clone()},
                        json!({"files":model.file_list,"total_bytes":model.total_bytes,"architecture":model.architecture,"quantization":model.quantization,"fixture":synthetic_cpu,
                            "pinned":model.pinned,"provenance_check":model.provenance_check})).await.map_err(bridge_error)?
                }
            }
            (&Method::POST, "fusion-feature") => {
                let enabled = input["enabled"].as_bool().ok_or_else(invalid)?;
                if self.training_lab() && !app.registered_workspace {
                    // Worker-only lab, no local Coordinator to reconfigure.
                    if state.lab.is_some()
                        || state.preferences.participation.training_allowed()
                        || (enabled
                            && (input["local_training_only"] != true
                                || !state.preferences.participation.has_consent()))
                    {
                        return Err(blocked());
                    }
                } else if enabled {
                    let lab = state
                        .lab
                        .as_ref()
                        .filter(|lab| lab.active())
                        .ok_or_else(unavailable)?;
                    lab.coordinator
                        .enable_fusion_evaluation()
                        .await
                        .map_err(bridge_error)?;
                    lab.coordinator
                        .enable_fusion_training()
                        .await
                        .map_err(bridge_error)?;
                } else if state.lab.is_some() {
                    return Err(error(
                        StatusCode::CONFLICT,
                        "NATIVE_COMPUTE_REQUIRES_STOP",
                        "Stop the Coordinator before disabling active Fusion protocols",
                    ));
                }
                if !enabled {
                    state.cancel_mlx_probe();
                }
                let mut prefs = state.preferences.clone();
                prefs.fusion = enabled;
                Self::save(app, &prefs)?;
                state.preferences = prefs;
                json!({"enabled":enabled})
            }
            (&Method::POST, "lab/start" | "lab/auto-start") => {
                if state.lab.as_ref().is_some_and(Lab::active) {
                    return Err(error(
                        StatusCode::CONFLICT,
                        "CONFLICT",
                        "A native Coordinator is already running",
                    ));
                }
                state.stop_lab().await.map_err(|_| unavailable())?;
                state.lab = Some(self.start(app, &state.preferences, &input).await?);
                return self.snapshot(app, &state).await.map(ok);
            }
            (&Method::POST, "lab/stop") => {
                state.stop_lab().await.map_err(|_| unavailable())?;
                return self.snapshot(app, &state).await.map(ok);
            }
            (&Method::POST, "lab/join-self") => {
                self.join_shadow_worker(app, &mut state).await?;
                return self.snapshot(app, &state).await.map(ok);
            }
            (&Method::POST, "lab/worker-stop") => {
                state.stop_worker().await.map_err(|_| unavailable())?;
                return self.snapshot(app, &state).await.map(ok);
            }
            (&Method::GET, "diagnostics") => {
                let setup = &state.preferences.setup;
                let storage = state
                    .worker
                    .as_ref()
                    .map(|worker| worker.runtime.snapshot());
                json!({
                    "schema_version":1,"created_at":clock(),"owner":"rust","state":setup.preparation["status"],
                    "reason":setup.preparation["reason"],"coordinator_running":state.lab.as_ref().is_some_and(Lab::active),
                    "runtime":setup.runtime,"model":setup.model,"worker":worker_view(&state),"events":[],"capabilities":capabilities(self.transfer_identity.is_some(), self.evaluation_preview()),
                    "storage_delivery":storage.as_ref().and_then(|s| s.storage_delivery.as_ref()),
                    "storage_charged_bytes":storage.as_ref().map(|s| s.charged_payload_bytes),
                    "local_memory_profiles":mlx_preflight::record(app, setup)?
                })
            }
            (&Method::GET, "events") => json!([]),
            (&Method::POST, "policy" | "policy/preset") => {
                if self.transfer_identity.is_some() {
                    let mut prefs = state.preferences.clone();
                    prefs.policy = next_policy(&prefs.policy, route, &input)?;
                    Self::save(app, &prefs)?;
                    state.begin_worker_stop();
                    state.preferences = prefs;
                    drop(state);
                    let state = self.reconcile_storage(app).await?;
                    return self.snapshot(app, &state).await.map(ok);
                }
                if state.worker.is_some()
                    || state.setup_job.is_some()
                    || state.mlx_probe.is_some()
                    || state
                        .lab
                        .as_ref()
                        .is_some_and(|lab| lab.generator.available_permits() == 0)
                {
                    return Err(error(
                        StatusCode::CONFLICT,
                        "NATIVE_COMPUTE_REQUIRES_STOP",
                        "Stop the laboratory workload before replacing its scoped policy",
                    ));
                }
                let mut prefs = state.preferences.clone();
                prefs.policy = next_policy(&prefs.policy, route, &input)?;
                Self::save(app, &prefs)?;
                state.preferences = prefs;
                return self.snapshot(app, &state).await.map(ok);
            }
            (_, r) if r.starts_with("fusion/") && !state.preferences.fusion => {
                return Err(disabled());
            }
            (&Method::POST, "fusion/memory-preflight/cancel") => {
                state.cancel_mlx_probe();
                json!({"cancel_requested":state.mlx_probe.is_some()})
            }
            (&Method::POST, "fusion/memory-preflight")
                if input
                    .get("request")
                    .unwrap_or(&input)
                    .get("device_id")
                    .is_none() =>
            {
                use kvalah_core::ErrorCode;
                if state.mlx_probe.is_some() || state.setup_job.is_some() {
                    return Err(participation::domain(
                        ErrorCode::Conflict,
                        "A local preparation operation is already active",
                    ));
                }
                let prefs = state.preferences.clone();
                if prefs.participation.link.is_some() && !prefs.participation.has_consent() {
                    return Err(participation::domain(
                        ErrorCode::ConsentRequired,
                        "Accept the active project consent before running preflight",
                    ));
                }
                let stop = app.shutdown.child_token();
                let _cancel_on_disconnect = stop.clone().drop_guard();
                let (finished, done) = watch::channel(false);
                state.mlx_probe = Some((stop.clone(), done));
                drop(state);
                let app = app.clone();
                tokio::spawn(async move {
                    let input = input.get("request").cloned().unwrap_or(input);
                    #[cfg(windows)]
                    let result = if prefs
                        .setup
                        .runtime
                        .as_ref()
                        .is_some_and(|r| r.backend == "cuda")
                    {
                        windows_preflight::run(&app, prefs, input, stop).await
                    } else {
                        mlx_preflight::run(&app, prefs, input, stop).await
                    };
                    #[cfg(not(windows))]
                    let result = mlx_preflight::run(&app, prefs, input, stop).await;
                    app.compute.inner.lock().await.mlx_probe = None;
                    finished.send_replace(true);
                    result
                })
                .await
                .map_err(|_| unavailable())??
            }
            (&Method::GET, "fusion/inputs" | "fusion/state") => {
                let lab = state
                    .lab
                    .as_ref()
                    .filter(|lab| lab.active())
                    .ok_or_else(unavailable)?;
                let coordinator = lab.coordinator.clone();
                let compositions = lab.compositions.clone();
                let prefs = state.preferences.clone();
                drop(state);
                let mut builder = fusion_builder::inputs(&coordinator, &prefs).await?;
                builder["local_memory_profiles"] = json!(mlx_preflight::record(app, &prefs.setup)?);
                builder["composition_runs"] = json!(compositions.catalog(&coordinator).await?);
                if route == "fusion/inputs" {
                    builder
                } else {
                    let mut view = coordinator
                        .desktop_fusion_catalog()
                        .await
                        .map_err(bridge_error)?;
                    view["builder"] = builder;
                    view
                }
            }
            (
                &Method::POST,
                "fusion/estimate"
                | "fusion/expert/create"
                | "fusion/expert/export"
                | "fusion/compose"
                | "fusion/composition-control",
            ) => {
                let lab = state
                    .lab
                    .as_ref()
                    .filter(|lab| lab.active())
                    .ok_or_else(unavailable)?;
                let coordinator = lab.coordinator.clone();
                let compositions = lab.compositions.clone();
                let stop = lab.stop.child_token();
                let prefs = state.preferences.clone();
                drop(state);
                match route {
                    "fusion/estimate" => {
                        expert_admin::estimate(&coordinator, &prefs, input).await?
                    }
                    "fusion/expert/create" => {
                        expert_admin::create(app, &coordinator, &prefs, input).await?
                    }
                    "fusion/expert/export" => expert_admin::export(&coordinator, input).await?,
                    "fusion/compose" => {
                        compositions
                            .start(app, &prefs, &coordinator, input, stop)
                            .await?
                    }
                    _ => compositions.control(&coordinator, input).await?,
                }
            }
            (
                &Method::POST,
                "fusion/recommend"
                | "fusion/version-evaluate"
                | "fusion/memory-preflight"
                | "fusion/preview"
                | "fusion/start",
            ) => {
                let coordinator = state
                    .lab
                    .as_ref()
                    .filter(|lab| lab.active())
                    .ok_or_else(unavailable)?
                    .coordinator
                    .clone();
                let prefs = state.preferences.clone();
                drop(state);
                match route {
                    "fusion/recommend" => {
                        fusion_builder::recommend(&coordinator, &prefs, input).await?
                    }
                    "fusion/version-evaluate" => {
                        fusion_admin::version_evaluate(app, &prefs, &coordinator, input).await?
                    }
                    "fusion/memory-preflight" => {
                        fusion_admin::memory_preflight(&coordinator, input).await?
                    }
                    "fusion/start" => coordinator
                        .start_fusion_training(
                            fusion_admin::training_request(&input, &prefs, true)?,
                            digest(
                                &input,
                                if input.get("request").is_some() {
                                    "approved"
                                } else {
                                    "preview_sha256"
                                },
                            )?,
                        )
                        .await
                        .map_err(bridge_error)?,
                    _ => coordinator
                        .fusion_training_preview(fusion_admin::training_request(
                            &input, &prefs, false,
                        )?)
                        .await
                        .map_err(bridge_error)?,
                }
            }
            (&Method::POST, "fusion/generate") => {
                let lab = state
                    .lab
                    .as_ref()
                    .filter(|lab| lab.active())
                    .ok_or_else(unavailable)?;
                let generation =
                    fusion_generation::start(app, lab, &state.preferences, input).await?;
                drop(state);
                return generation.response().await;
            }
            _ => {
                let lab = state
                    .lab
                    .as_ref()
                    .filter(|lab| lab.active())
                    .ok_or_else(unavailable)?;
                self.coordinator(lab, method, route, input).await?
            }
        };
        Ok(ok(value))
    }

    async fn snapshot(&self, app: &App, state: &Inner) -> ApiResult<Value> {
        if !state.preferences.enabled {
            return Ok(
                json!({"feature_enabled":false,"backend":"rust","control_binding":action_binding(app,state)?,"capabilities":capabilities(self.transfer_identity.is_some(), self.evaluation_preview())}),
            );
        }
        let lab = match state.lab.as_ref().filter(|lab| lab.active()) {
            Some(lab) => {
                let mut catalog = lab
                    .coordinator
                    .desktop_catalog()
                    .await
                    .map_err(bridge_error)?;
                catalog["info"] = json!({"running":true,"endpoint":lab.endpoint,"bind_ip":lab.bind_ip,
                    "port":lab.port,"fingerprint":lab.fingerprint,"project_id":lab.project});
                catalog["self_device"] =
                    json!(state.worker.as_ref().map(|worker| worker.runtime.device()));
                catalog["smoke"] =
                    smoke::readiness(&lab.coordinator, &state.preferences, None).await?;
                catalog
            }
            None => Value::Null,
        };
        let mut policy =
            serde_json::to_value(&state.preferences.policy).map_err(|_| ApiError::internal())?;
        policy["fusion_training"] = Value::Bool(false);
        policy["fusion_peer_downloads"] = Value::Bool(false);
        policy["policy_version"] = json!(1);
        let hours = |time: u16| format!("{:02}:{:02}", time / 60, time % 60);
        let (from, to) = state
            .preferences
            .policy
            .quiet_hours
            .unwrap_or((23 * 60, 7 * 60));
        policy["quiet_hours"] = json!({"enabled":state.preferences.policy.quiet_hours.is_some(),"from":hours(from),"to":hours(to)});
        policy["activity_mode"] = json!(if state.preferences.policy.strict_activity {
            "strict"
        } else {
            "cooperative"
        });
        let nominal = (f64::from(state.preferences.policy.gpu_target_pct)
            * state.preferences.policy.daily_hours
            * 3.0)
            .round()
            / 10.0;
        let participation = &state.preferences.participation;
        let setup = &state.preferences.setup;
        let link = participation.link_view(state.worker.as_ref());
        let mut missing = Vec::new();
        if setup.runtime.is_none() {
            missing.push("runtime");
        }
        if setup
            .model
            .as_ref()
            .is_none_or(|model| !model.architecture_ok)
        {
            missing.push("model");
        }
        if link.is_null() {
            missing.push("link");
        }
        if !setup.verified_preflight() {
            missing.push("preflight");
        }
        let worker = worker_view(state);
        let storage_supported = self.transfer_identity.is_some() || self.fixture_mode;
        let compute_supported = self.transfer_identity.is_none();
        let evaluation_supported = self.evaluation_preview();
        let evaluation_setup =
            evaluation_supported.then(|| preparation::evaluation_setup(app, setup));
        let evaluation_configured = evaluation_setup.as_ref().is_some_and(|setup| setup.is_ok());
        let evaluation_reason = if !evaluation_supported {
            None
        } else if !participation.evaluation_allowed() {
            Some("CONSENT_REQUIRED")
        } else if let Some(Err(error)) = evaluation_setup.as_ref() {
            error.code.or(Some("SETUP_REQUIRED"))
        } else if worker["connection_ready"] != true {
            Some("CONNECTING")
        } else if let Some(reason) = worker["evaluation_sensor_reason"]
            .as_str()
            .or_else(|| worker["runtime_error"].as_str())
            .or_else(|| worker["compute_blocking_reason"].as_str())
        {
            Some(reason)
        } else if worker["lanes"]["compute"]["progress"]["code"] == "EVALUATION_PREFLIGHT_REQUIRED"
            || worker["evaluation_approved_preflights"]
                .as_u64()
                .unwrap_or(0)
                == 0
        {
            Some("EVALUATION_PREFLIGHT_REQUIRED")
        } else {
            worker["lanes"]["compute"]["last_error"].as_str()
        };
        let storage_reason = worker["transfer_blocking_reason"].as_str().or_else(|| {
            worker["storage_admission"]["reason"]
                .as_str()
                .filter(|reason| {
                    matches!(
                        *reason,
                        "STORAGE_PART_WINDOW" | "STORAGE_PAYLOAD_MEMORY" | "TRAFFIC_CAP"
                    )
                })
        });
        let roles = json!({
            "native_training_lab":{
                "supported":self.training_lab(),"consented":self.training_lab() && participation.training_allowed(),
                "ready":null,
                "activity":worker["lanes"]["compute"],"reason":worker["compute_blocking_reason"]
            },
            "storage":{
                "supported":storage_supported,"configured":!link.is_null(),"consented":participation.storage_allowed(),
                "activity":worker["lanes"]["storage"],
                "ready":storage_supported && worker["transfer_ready"] == true && storage_reason.is_none(),
                "reason":storage_reason
            },
            "compute":{
                "supported":compute_supported,"consented":participation.compute_allowed(),
                "ready":compute_supported && worker["compute_ready"] == true,
                "reason":worker["compute_blocking_reason"],"missing":missing
            },
            "evaluation":{
                "supported":evaluation_supported,"configured":evaluation_configured,
                "consented":evaluation_supported && participation.evaluation_allowed(),
                "ready":evaluation_supported && worker["runtime_ready"]==true && evaluation_reason.is_none(),
                "reason":evaluation_reason,"activity":worker["lanes"]["compute"],
                "context":setup.evaluation_context,"preflights":worker["evaluation_preflights"],
                "approved_preflights":worker["evaluation_approved_preflights"]
            },
            "delivery":{
                "supported":evaluation_supported,"configured":!link.is_null(),
                "consented":evaluation_supported && participation.evaluation_allowed(),
                "ready":evaluation_supported && worker["delivery_ready"]==true,
                "reason":worker["lanes"]["delivery"]["last_error"],"activity":worker["lanes"]["delivery"],
                "committed":worker["committed"]
            }
        });
        let (phase, reason) = if !participation.enabled {
            ("DISABLED", None)
        } else if !participation.has_consent() {
            ("CONSENT_PENDING", Some("CONSENT_REQUIRED"))
        } else if participation.paused {
            ("PAUSED", Some("manual_pause"))
        } else if participation.storage_allowed() && !participation.compute_allowed() {
            if worker["connection_ready"] != true {
                ("CONNECTING", worker["last_error"].as_str())
            } else if let Some(reason) = worker["transfer_blocking_reason"].as_str() {
                ("PAUSED", Some(reason))
            } else if let Some(
                reason @ ("STORAGE_PART_WINDOW" | "STORAGE_PAYLOAD_MEMORY" | "TRAFFIC_CAP"),
            ) = worker["storage_admission"]["reason"].as_str()
            {
                ("PAUSED", Some(reason))
            } else {
                (
                    worker["state"].as_str().unwrap_or("READY"),
                    worker["last_error"].as_str(),
                )
            }
        } else if !missing.is_empty() && worker["transfer_ready"] != true {
            ("SETUP_REQUIRED", missing.first().copied())
        } else {
            (
                worker["state"].as_str().unwrap_or("READY"),
                worker["last_error"].as_str(),
            )
        };
        let mut result = json!({
            "backend":"rust","feature_enabled":true,"expert_fusion_enabled":state.preferences.fusion,
            "version":"0.3.0","app_version":app.version,"revision":clock(),"test_mode":self.fixture_mode,
            "platform":if cfg!(windows){"win32"}else if cfg!(target_os="macos"){"darwin"}else{"linux"},
            "state":phase,"reason":reason,"missing":missing,
            "roles":roles,"active_preset":active_preset(&state.preferences.policy),
            "storage_memory":{
                "reserve_bytes":state.preferences.policy.storage_reserve_bytes(),
                "source":if state.preferences.policy.storage_free_ram_mib.is_some() {"explicit_role_reserve"} else {"shared_reserve"}
            },
            "participation":participation.enabled,"manual_pause":participation.paused,"preparation":setup.preparation,
            "download_offer":setup.offer,"consent":participation.consent_view(),"policy":policy,
            "nominal_monthly_hours":nominal,"budget":null,"month":null,"measured":null,
            "governor":{"decision":state.worker.as_ref().and_then(|w|participation.link.as_ref().map(|_| json!(w.runtime.admission()))).unwrap_or_else(||json!({"run":false,"reason":"NO_NATIVE_WORKER"})),"sensors":{},"broker":true},
            "profile":setup.profile_view(),
            "runtime":setup.runtime,"model":setup.model,"preflight":setup.preflight,"link":link,"identity":participation.link.as_ref().map(|link|json!({"device_id":link.device_id})),"worker":worker,
            "local_memory_profiles":mlx_preflight::record(app, setup)?,"local_memory_preflight_running":state.mlx_probe.is_some(),
            "connection":null,"last_error":null,"lab":lab,"lab_addresses":["127.0.0.1","auto"],
            "legacy":app.data.read("compute-native-legacy.json",4<<20).map_err(bridge_error)?.map(|bytes|serde_json::from_slice::<Value>(&bytes).map_err(|_|ApiError::internal())).transpose()?,"events":[],
            "capabilities":capabilities(self.transfer_identity.is_some(), self.evaluation_preview())
        });
        result["control_binding"] = action_binding(app, state)?;
        result["migration_boundary"] =
            json!(node_profile::migration_boundary(&app.data).map_err(|_| unavailable())?);
        Ok(result)
    }

    async fn coordinator(
        &self,
        lab: &Lab,
        method: Method,
        route: &str,
        input: Value,
    ) -> ApiResult<Value> {
        let coordinator = &lab.coordinator;
        let value =
            match (&method, route) {
                (&Method::GET, "lab/catalog") => coordinator.desktop_catalog().await,
                (&Method::GET, "lab/events") | (&Method::POST, "lab/events") => coordinator
                    .desktop_events(input["after"].as_u64().unwrap_or(0), input["tail"] == true)
                    .await
                    .map(|events| json!(events)),
                (&Method::POST, "lab/pairing") => {
                    let mut invitation = coordinator
                        .create_pairing(input["alias"].as_str())
                        .await
                        .map_err(bridge_error)?;
                    let code = invitation["code"].as_str().ok_or_else(ApiError::internal)?;
                    invitation["pairing"] = json!(pairing_uri(lab, code));
                    return Ok(invitation);
                }
                (&Method::POST, "lab/approve") => coordinator.approve_device(device(&input)?).await,
                (&Method::POST, "lab/storage/enqueue") => {
                    coordinator
                        .enqueue_storage(
                            device(&input)?,
                            digest(&input, "artifact")?,
                            digest(&input, "layout")?,
                            decode(input["window"].clone())?,
                        )
                        .await
                }
                (&Method::POST, "lab/storage/status") => {
                    coordinator
                        .storage_status(decode(input["id"].clone())?)
                        .await
                }
                (&Method::POST, "lab/storage/cancel") => {
                    coordinator
                        .cancel_storage(decode(input["id"].clone())?)
                        .await
                }
                (&Method::POST, "lab/rename") => {
                    coordinator
                        .rename_device(device(&input)?, string(&input, "alias")?)
                        .await
                }
                (&Method::POST, "lab/import-artifact") => {
                    let kind = string(&input, "kind")?;
                    let encoded = input["content"]
                        .as_str()
                        .filter(|value| value.len() <= 16 << 20)
                        .ok_or_else(invalid)?;
                    let bytes = STANDARD.decode(encoded).map_err(|_| invalid())?;
                    coordinator
                        .import_artifact(bytes, kind)
                        .await
                        .map(|artifact| json!(artifact))
                }
                (&Method::POST, "lab/drain") => {
                    coordinator
                        .drain_device(device(&input)?, input["on"] != false)
                        .await
                }
                (&Method::POST, "lab/revoke") => coordinator.revoke_device(device(&input)?).await,
                (&Method::POST, "lab/device") => coordinator
                    .device_report(device(&input)?)
                    .await
                    .map(|mut value| {
                        if let Some(fields) = value.as_object_mut() {
                            fields.remove("session_id");
                        }
                        value
                    }),
                (&Method::POST, "lab/dry-run") => {
                    let contract: RoundContract = decode(input["contract"].clone())?;
                    contract
                        .preview()
                        .map(|r| json!({"digest":r.digest(),"contract":r.contract()}))
                }
                (&Method::POST, "lab/create") => {
                    let plan: ExperimentPlan = decode(input["plan"].clone())?;
                    coordinator.create_experiment(plan).await
                }
                (&Method::POST, "lab/experiment/start") => {
                    coordinator.start_experiment(experiment(&input)?).await
                }
                (&Method::POST, "lab/experiment/pause") => {
                    coordinator
                        .pause_experiment(experiment(&input)?, true)
                        .await
                }
                (&Method::POST, "lab/experiment/resume") => {
                    coordinator
                        .pause_experiment(experiment(&input)?, false)
                        .await
                }
                (&Method::POST, "lab/experiment/cancel") => {
                    coordinator.cancel_experiment(experiment(&input)?).await
                }
                (&Method::POST, "lab/experiment/finish") => {
                    coordinator.finish_after_round(experiment(&input)?).await
                }
                (&Method::POST, "lab/experiment/status") => {
                    let id = experiment(&input)?;
                    let rounds = coordinator
                        .desktop_rounds(id.to_string())
                        .await
                        .map_err(bridge_error)?;
                    coordinator
                        .experiment_status(id)
                        .await
                        .map(|status| json!({"status":status,"rounds":rounds}))
                }
                (&Method::GET, "fusion/evaluation-runs") => coordinator.desktop_evaluations().await,
                (&Method::POST, "fusion/evaluation-preview") => {
                    coordinator
                        .preview_evaluation(fusion_admin::evaluation_request(&input)?)
                        .await
                }
                (&Method::POST, "fusion/control") => {
                    coordinator
                        .desktop_control_training(
                            string(&input, "id")?.into(),
                            string(&input, "action")?.into(),
                        )
                        .await
                }
                (&Method::POST, "fusion/evaluation-start") => {
                    let request = fusion_admin::evaluation_request(&input)?;
                    coordinator.start_evaluation(request).await
                }
                (&Method::POST, "fusion/evaluation-cancel") => {
                    coordinator
                        .cancel_desktop_evaluation(string(&input, "id")?.to_owned())
                        .await
                }
                (&Method::POST, "fusion/evaluation-export") => {
                    coordinator
                        .evaluation_evidence(string(&input, "id")?.to_owned())
                        .await
                }
                (&Method::POST, "fusion/evaluation-trust") => {
                    coordinator
                        .trust_evaluation_calibration(
                            digest(&input, "id")?,
                            input["trusted"].as_bool().ok_or_else(invalid)?,
                        )
                        .await
                }
                (&Method::POST, "fusion/assignment-control") if input["kind"] == "evaluation" => {
                    coordinator
                        .control_evaluation(
                            string(&input, "id")?.to_owned(),
                            device(&input)?,
                            string(&input, "action")?.to_owned(),
                        )
                        .await
                }
                (&Method::POST, "fusion/assignment-control") if input["kind"] == "training" => {
                    coordinator
                        .desktop_control_training_assignment(
                            string(&input, "id")?.into(),
                            device(&input)?,
                            string(&input, "action")?.into(),
                        )
                        .await
                }
                (&Method::POST, "fusion/memory-trust") => {
                    coordinator
                        .trust_training_calibration(
                            digest(&input, "id")?,
                            input["trusted"].as_bool().ok_or_else(invalid)?,
                        )
                        .await
                }
                (&Method::POST, "fusion/training-evidence") => {
                    coordinator
                        .training_round_evidence(string(&input, "id")?.to_owned())
                        .await
                }
                (&Method::POST, "fusion/expert/history") => coordinator
                    .desktop_experts()
                    .versions(string(&input, "id")?.to_owned())
                    .await
                    .map(|versions| json!({"versions":versions})),
                (&Method::POST, "fusion/test-evidence") => {
                    coordinator
                        .desktop_experts()
                        .test_evidence(digest(&input, "id")?)
                        .await
                }
                (&Method::POST, "fusion/expert/compare") => {
                    coordinator
                        .desktop_experts()
                        .compare(
                            string(&input, "id")?.to_owned(),
                            decode(input["left"].clone())?,
                            decode(input["right"].clone())?,
                        )
                        .await
                }
                (&Method::POST, "fusion/expert/clone") => {
                    return fork_expert(coordinator, decode(input)?).await;
                }
                (&Method::POST, "fusion/expert/archive") => coordinator
                    .desktop_experts()
                    .transition(
                        string(&input, "id")?.to_owned(),
                        decode(input["from"].clone())?,
                        Status::Archived,
                        Timestamp::try_from(clock()).map_err(bridge_error)?,
                    )
                    .await
                    .map(|expert| json!(expert)),
                (&Method::POST, "fusion/models/assemble") => coordinator
                    .desktop_assemble(decode::<AssemblyRequest>(input)?.into())
                    .await
                    .map(|value| json!(value)),
                (&Method::POST, "fusion/models/publish") => coordinator
                    .desktop_publish(digest(&input, "hash")?)
                    .await
                    .map(|value| json!(value)),
                (&Method::POST, "fusion/models/rollback") => coordinator
                    .desktop_rollback(digest(&input, "hash")?)
                    .await
                    .map(|value| json!(value)),
                _ => return Err(blocked()),
            };
        value.map_err(bridge_error)
    }
}

fn capabilities(sealed_worker: bool, preview: bool) -> Value {
    if preview {
        return json!({"owner":"rust","worker":"native_preview","storage_only":false,"coordinator":false,
            "training":false,"evaluation":true,"native_smoke":false,"node_delegation":false,
            "identity":"os_sealed","roles_schema":2,"evaluation_preflight":"signed_remote_profile"});
    }
    if sealed_worker {
        return json!({"owner":"rust","worker":"native_storage","storage_only":true,"coordinator":false,
            "training":false,"evaluation":false,"native_smoke":false,"node_delegation":false,"identity":"os_sealed"});
    }
    json!({
        "owner":"rust","coordinator":"native_kc2_loopback_fixture",
        "worker":"native_governed_mock","python_sidecar":"supervised_local_runtime","compute_onboarding":"native_lab",
        "expert_fusion_model_execution":"native_cpu_lab","native_smoke":true,"offload":"pending",
        "native_local_evaluation":{"cuda":cfg!(windows),"mlx":cfg!(all(target_os="macos",target_arch="aarch64"))},
        "native_admin_schema":1,"legacy_gui_experiment_creation":"pending","node_delegation":false
    })
}

fn worker_view(state: &Inner) -> Value {
    let Some(native) = &state.worker else {
        return Value::Null;
    };
    let observed = native.runtime.snapshot();
    let sample = native.runtime.admission_sensors();
    let preferences = &state.preferences;
    let enabled = preferences.participation.enabled
        && !preferences.participation.paused
        && preferences.participation.has_consent();
    let ready = enabled
        && preferences.participation.compute_allowed()
        && preferences.setup.mock_ready()
        && observed.ready
        && observed.compute_blocking_reason.is_none();
    let transfer_ready = enabled && observed.storage_ready;
    json!({
        "owner":"rust","mode":if enabled {"active"}else{"shadow"},"device_id":native.runtime.device(),
        "state":observed.phase,"live":observed.live,"connected":observed.connected,
        "connection_ready":observed.connected,"transfer_ready":transfer_ready,
        "transfer_blocking_reason":observed.transfer_blocking_reason,
        "storage_admission":observed.storage_admission,
        "transfer_progress":observed.storage_delivery.as_ref().map(|report| json!({
            "phase":report.phase,"durable_bytes":report.durable_bytes,"total_bytes":report.bytes,
            "assignment":report.id,"generation":report.generation,
            "artifact_sha256":report.artifact,"grant_sequence":report.grant_sequence,
            "confirmed_at_ms":report.confirmed_at,"measured_wall_ms":report.measured_wall_ms,
            "confirmation":if report.phase=="committed" {Some("authenticated_coordinator")}else{None}
        })),
        "admission_sensors":{
            "source":"worker_governor","ram_available_bytes":sample.ram_available_bytes,
            "ram_observed_at_ms":sample.ram_observed_at,
            "ram_age_ms":sample.ram_observed_at.and_then(|at|clock().checked_sub(at)),
            "idle_seconds":sample.idle_s,"on_battery":sample.on_battery,"game":sample.game
        },
        "compute_ready":ready,"compute_blocking_reason":observed.compute_blocking_reason,
        "delivery_ready":enabled && observed.delivery_ready,
        "ready":ready,"runtime_ready":observed.ready,"registration":observed.registration,
        "runtime_checked_at_ms":observed.runtime_checked_at_ms,"runtime_error":observed.runtime_error,
        "last_error":observed.last_error,"last_heartbeat_at_ms":observed.last_heartbeat_at_ms,
        "connection_epoch":observed.connection_epoch,"training_invocations":observed.training_invocations,
        "optimizer_steps":observed.optimizer_steps,"python_backend":observed.runtime.as_ref().map(|r|&r["backend"]),
        "accepted":observed.accepted,"committed":observed.committed,"task":observed.active_task,
        "lanes":observed.lanes,"evaluation_invocations":observed.evaluation_invocations,
        "evaluation_preflights":observed.evaluation_preflights,"evaluation_approved_preflights":observed.evaluation_approved_preflights,"evaluation_sensor_reason":observed.evaluation_sensor_reason,
        "python_pid":observed.python_pid
    })
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    #[test]
    fn daily_hours_are_independent_of_resource_preset() {
        let default = host::platform_default_policy();
        assert_eq!(
            (
                default.daily_hours,
                default.cpu_target_pct,
                default.gpu_target_pct
            ),
            (4.0, 10, 10)
        );
        let req = json!({"revision":0,"policy":{"daily_hours":24.0,"profile":"full",
            "extended_hours":true,"cpu_target_pct":15,"gpu_target_pct":25}});
        let custom = next_policy(&default, "policy", &req).unwrap();
        assert!(next_policy(&custom, "policy", &req).is_err());
        let balanced = next_policy(
            &custom,
            "policy/preset",
            &json!({"revision":1,"id":"balanced"}),
        )
        .unwrap();
        assert_eq!(active_preset(&balanced), Some("balanced"));
        assert_eq!(
            balanced,
            Policy {
                revision: 2,
                cpu_target_pct: 25,
                ..custom
            }
        );
        let lower = next_policy(
            &balanced,
            "policy",
            &json!({"revision":2,
            "policy":{"daily_hours":3.5,"profile":"custom","extended_hours":false}}),
        )
        .unwrap();
        assert_eq!(
            lower,
            Policy {
                revision: 3,
                gpu_target_pct: 25,
                cpu_target_pct: 25,
                daily_hours: 3.5,
                profile: GovernorProfile::Custom,
                ..default
            }
        );
    }

    #[test]
    fn policy_keeps_shared_default_and_changes_storage_reserve_only_explicitly() {
        let default = Policy::default();
        assert_eq!(default.storage_reserve_bytes(), 2 << 30);
        let patch = |policy: &Policy, value: Value| {
            next_policy(
                policy,
                "policy",
                &json!({"revision":policy.revision,"policy":value}),
            )
        };
        let isolated = patch(&default, json!({"storage_free_ram_mib":1024})).unwrap();
        let idle = patch(&isolated, json!({"idle_minutes":7,"daily_traffic_mb":120})).unwrap();
        assert_eq!(idle.storage_reserve_bytes(), 1024 << 20);
        assert_eq!(idle.idle_minutes, 7.0);
        assert_eq!(idle.daily_traffic_mb, 120.0);
        let kept = patch(
            &idle,
            json!({"min_free_ram_gib":2.5,"storage_free_ram_mib":1024}),
        )
        .unwrap();
        assert_eq!(kept.storage_reserve_bytes(), 1024 << 20);
        let inherited = patch(&kept, json!({"min_free_ram_gib":3.5})).unwrap();
        assert_eq!(inherited.storage_free_ram_mib, None);
        assert_eq!(inherited.storage_reserve_bytes(), 3584 << 20);
        assert_eq!(
            patch(&kept, json!({"storage_free_ram_mib":null}))
                .unwrap()
                .storage_free_ram_mib,
            None
        );
        assert!(patch(&default, json!({"storage_free_ram_mib":262144})).is_ok());
        for invalid in [
            json!({"revision":0}),
            json!({"policy_version":1}),
            json!({"fusion_training":false}),
            json!({"storage_free_ram_mib":1023}),
            json!({"storage_free_ram_mib":262145}),
            json!({"storage_free_ram_mib":-1}),
            json!({"storage_free_ram_mib":"1024"}),
            json!({"min_free_ram_gib":-1}),
            json!({"idle_minutes":"x"}),
        ] {
            assert!(patch(&default, invalid).is_err());
        }
        let stale = next_policy(
            &inherited,
            "policy",
            &json!({"revision":0,"policy":{"idle_minutes":6}}),
        );
        assert_eq!(stale.unwrap_err().status, StatusCode::CONFLICT);
    }
}
