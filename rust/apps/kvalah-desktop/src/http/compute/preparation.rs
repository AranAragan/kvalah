use super::{participation::domain, *};
use crate::ownership::Lease;
use kvalah_core::ErrorCode;
use kvalah_governor::{Governor, Ledger, Moment, Phase, Sensors};
use kvalah_python::{Config as PythonConfig, Request as PythonRequest, Supervisor, identity};
use kvalah_scheduler::Workload;
use std::{path::Path, time::Instant};

pub(super) const TEST_PROFILE: &str = "tiny-test-ffa-r4";
pub(super) const OFFICIAL_PROFILE: &str = "ministral3b-ffa-r8-v1";
const LEDGER: &str = "compute-local-ledger.json";

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Runtime {
    pub python: PathBuf,
    pub backend: String,
    pub probe: Value,
    pub checked_at: u64,
    pub checked_app_version: String,
    pub verification: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Model {
    pub model_dir: PathBuf,
    pub variant_id: String,
    pub files_digest: Sha256Digest,
    pub file_list: Vec<Value>,
    pub files: usize,
    pub total_bytes: u64,
    pub architecture: Value,
    pub architecture_ok: bool,
    pub quantization: Value,
    pub pinned: Value,
    pub provenance: String,
    pub provenance_check: Value,
    pub verified_at: u64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Setup {
    pub profile_id: String,
    pub runtime: Option<Runtime>,
    pub model: Option<Model>,
    pub preflight: Value,
    pub evaluation_context: u16,
    pub requested: bool,
    pub preparation: Value,
    pub offer: Option<super::model_assets::Offer>,
    pub approval: Option<super::model_assets::Approval>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            profile_id: TEST_PROFILE.into(),
            runtime: None,
            model: None,
            preflight: Value::Null,
            evaluation_context: 256,
            requested: false,
            preparation: json!({"phase":null,"status":"idle"}),
            offer: None,
            approval: None,
        }
    }
}

impl Setup {
    pub fn clear_request(&mut self) {
        self.requested = false;
        self.offer = None;
        self.approval = None;
        self.preparation = json!({"phase":null,"status":"idle"});
    }

    pub fn verified_preflight(&self) -> bool {
        self.runtime
            .as_ref()
            .zip(self.model.as_ref())
            .is_some_and(|(runtime, model)| {
                self.preflight["ok"] == true
                    && self.preflight["files_digest"] == json!(model.files_digest)
                    && self.preflight["backend"] == runtime.backend
                    && self.preflight["fingerprint"] == runtime.verification["fingerprint"]
                    && (!cfg!(windows)
                        || runtime.backend != "cuda"
                        || runtime.probe["cuda_device_uuid"].is_string()
                            && self.preflight["profile"]["cuda_device_uuid"]
                                == runtime.probe["cuda_device_uuid"])
                    && clock()
                        .checked_sub(self.preflight["at"].as_u64().unwrap_or_default())
                        .is_some_and(|age| age < 7 * 86_400_000)
            })
    }

    pub fn mock_ready(&self) -> bool {
        self.profile_id == TEST_PROFILE
            && self.runtime.as_ref().is_some_and(|p| p.backend == "mock")
            && self.verified_preflight()
    }

    pub fn profile_view(&self) -> Value {
        let variants = if self.profile_id == TEST_PROFILE {
            vec!["mock", "cpu-test", "mlx-test"]
        } else {
            vec!["cuda-nf4", "mlx-4bit"]
        };
        json!({"id":self.profile_id,"available":[TEST_PROFILE,OFFICIAL_PROFILE],"variants":variants,"runtime_variants":variants})
    }
}

pub(super) fn evaluation_setup<'a>(
    app: &App,
    setup: &'a Setup,
) -> ApiResult<(&'a Runtime, kvalah_worker::EvaluationModel, Sha256Digest)> {
    use kvalah_protocol::dto::Backend;

    if setup.profile_id != OFFICIAL_PROFILE || !matches!(setup.evaluation_context, 256 | 512) {
        return Err(domain(
            ErrorCode::SetupRequired,
            "Select a supported Evaluation profile",
        ));
    }
    let runtime = setup
        .runtime
        .as_ref()
        .filter(|runtime| {
            runtime.checked_app_version == app.version
                && runtime.probe["backend_ok"] == true
                && kvalah_platform::interpreter(&runtime.python).is_ok()
        })
        .ok_or_else(|| {
            domain(
                ErrorCode::RuntimeRequired,
                "Verify a local Evaluation runtime",
            )
        })?;
    let (backend, expected) = match runtime.backend.as_str() {
        "cuda" if cfg!(windows) && runtime.probe["cuda_device_uuid"].is_string() => {
            (Backend::Cuda, "cuda-nf4")
        }
        "mlx" if cfg!(all(target_os = "macos", target_arch = "aarch64")) => {
            (Backend::Mlx, "mlx-4bit")
        }
        _ => {
            return Err(domain(
                ErrorCode::RuntimeMismatch,
                "Unsupported local Evaluation backend",
            ));
        }
    };
    python_root(app)?;
    let fingerprint = digest(&runtime.verification, "fingerprint")?;
    let model = setup
        .model
        .as_ref()
        .filter(|model| {
            model.variant_id == expected
                && model.architecture_ok
                && model.model_dir.is_absolute()
                && model.model_dir.is_dir()
                && model.files > 0
                && model.files == model.file_list.len()
                && evaluation_model_provenance(model, &backend)
        })
        .ok_or_else(|| {
            domain(
                ErrorCode::ModelUnverified,
                "Verify the model and its pinned provenance",
            )
        })?;
    Ok((
        runtime,
        kvalah_worker::EvaluationModel {
            directory: model.model_dir.clone(),
            files_digest: model.files_digest,
            backend,
            max_context: setup.evaluation_context,
        },
        fingerprint,
    ))
}

fn evaluation_model_provenance(model: &Model, backend: &kvalah_protocol::dto::Backend) -> bool {
    use super::model_assets::{REVISION, SOURCE, pin};
    use kvalah_protocol::dto::Backend;

    match backend {
        Backend::Cuda => {
            model.pinned == pin(OFFICIAL_PROFILE, "cuda-nf4")
                && model.provenance == "verified"
                && model.provenance_check["verified"] == true
        }
        Backend::Mlx => {
            // The policy pin describes the MLX distribution. A verified local
            // conversion proves the source BF16 revision inside its own proof.
            let proof = &model.provenance_check;
            model.pinned == pin(OFFICIAL_PROFILE, "mlx-4bit")
                && model.provenance == "locally_attested"
                && proof["source"]["status"] == "official_revision_verified"
                && proof["source"]["repo"] == SOURCE
                && proof["source"]["revision"] == REVISION
                && proof["conversion"]["status"] == "local_attestation"
                && proof["conversion"]["admin_reviewed"] == true
                && proof["files_digest"] == json!(model.files_digest)
        }
        _ => false,
    }
}

#[cfg(test)]
#[test]
fn mlx_evaluation_binds_conversion_to_the_official_bf16_revision() {
    use super::model_assets::{REVISION, SOURCE, pin};
    use kvalah_protocol::dto::Backend;

    let digest = Sha256Digest::from_bytes([42; 32]);
    let mut model = Model {
        model_dir: PathBuf::new(),
        variant_id: "mlx-4bit".into(),
        files_digest: digest,
        file_list: vec![],
        files: 0,
        total_bytes: 0,
        architecture: Value::Null,
        architecture_ok: true,
        quantization: Value::Null,
        pinned: pin(OFFICIAL_PROFILE, "mlx-4bit"),
        provenance: "locally_attested".into(),
        provenance_check: json!({
            "source":{"status":"official_revision_verified","repo":SOURCE,"revision":REVISION},
            "conversion":{"status":"local_attestation","admin_reviewed":true},
            "files_digest":digest
        }),
        verified_at: 0,
    };
    assert!(evaluation_model_provenance(&model, &Backend::Mlx));
    assert!(!evaluation_model_provenance(&model, &Backend::Cuda));
    for (pointer, replacement) in [
        ("/source/repo", json!("other/model")),
        ("/source/revision", json!("another-revision")),
        ("/conversion/admin_reviewed", json!(false)),
        ("/files_digest", json!(Sha256Digest::from_bytes([7; 32]))),
    ] {
        let mut bad = model.clone();
        *bad.provenance_check.pointer_mut(pointer).unwrap() = replacement;
        assert!(!evaluation_model_provenance(&bad, &Backend::Mlx));
    }
    model.pinned = pin(OFFICIAL_PROFILE, "cuda-nf4");
    assert!(!evaluation_model_provenance(&model, &Backend::Mlx));
}

pub(super) fn python_root(app: &App) -> ApiResult<PathBuf> {
    app.public
        .parent()
        .ok_or_else(unavailable)?
        .join("compute/python")
        .canonicalize()
        .map_err(|_| unavailable())
}

fn venv_python(folder: &Path) -> PathBuf {
    folder.join(if cfg!(windows) {
        "Scripts/python.exe"
    } else {
        "bin/python"
    })
}

pub(super) fn bootstrap() -> Option<PathBuf> {
    let paths = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .map(|d| d.join("Programs/Python/Python312/python.exe"))
            .into_iter()
            .collect()
    } else {
        [
            "/opt/homebrew/bin/python3.12",
            "/Library/Frameworks/Python.framework/Versions/3.12/bin/python3.12",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>()
    };
    paths
        .into_iter()
        .find(|p| kvalah_platform::interpreter(p).is_ok())
}

pub(super) async fn create_runtime(
    context: LocalContext,
    bootstrap: PathBuf,
    plan: &super::model_assets::Plan,
    wheels: PathBuf,
    stop: CancellationToken,
) -> ApiResult<PathBuf> {
    let root = Directory::open(&context.path).map_err(bridge_error)?;
    root.child("runtimes", true)
        .map_err(bridge_error)?
        .child(&plan.id, true)
        .map_err(bridge_error)?;
    let environment = context.path.join("runtimes").join(&plan.id);
    let python = venv_python(&environment);
    let wheel_files = plan
        .files
        .iter()
        .map(|entry| wheels.join(&entry.name))
        .collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || {
        let (ownership, mut governor, started) =
            context.begin_local_work(Workload::ModelLoading, true, &stop)?;
        let mut execute = |program: &Path, args: &[&str], members: &[PathBuf]| -> ApiResult<()> {
            use std::process::{Command, Stdio};
            if stop.is_cancelled() {
                return Err(domain(ErrorCode::Stopped, "Runtime setup cancelled"));
            }
            context.admit(&mut governor, started, Phase::Preflight)?;
            let mut command = Command::new(program);
            command
                .args(args)
                .args(members)
                .env_remove("PYTHONPATH")
                .env("PYTHONNOUSERSITE", "1")
                .env(
                    "PIP_CONFIG_FILE",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .env("PIP_DISABLE_PIP_VERSION_CHECK", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut child =
                kvalah_platform::OwnedProcess::spawn(command).map_err(|_| unavailable())?;
            loop {
                if stop.is_cancelled() || started.elapsed() > Duration::from_secs(900) {
                    child.terminate().map_err(|_| unavailable())?;
                    return Err(domain(
                        ErrorCode::Stopped,
                        "Managed runtime setup cancelled or timed out",
                    ));
                }
                if let Some(status) = child.try_wait().map_err(|_| unavailable())? {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(domain(
                            ErrorCode::RuntimeRequired,
                            "Pinned Python environment setup failed",
                        ))
                    };
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        let result = (|| {
            execute(
                &bootstrap,
                &[
                    "-I",
                    "-c",
                    "import sys; assert sys.version_info[:2] == (3, 12)",
                ],
                &[],
            )?;
            if !python.is_file() {
                execute(&bootstrap, &["-I", "-m", "venv"], &[environment])?;
            }
            execute(
                &python,
                &[
                    "-I",
                    "-m",
                    "pip",
                    "--isolated",
                    "install",
                    "--no-index",
                    "--no-deps",
                    "--force-reinstall",
                ],
                &wheel_files,
            )?;
            execute(&python, &["-I", "-m", "pip", "--isolated", "check"], &[])?;
            Ok(python)
        })();
        let elapsed = started.elapsed().as_millis() as u64;
        governor.account(moment(started), elapsed, 0, elapsed, 0, None);
        save_ledger(&context.path, &governor)?;
        ownership.quiesced().map_err(|_| unavailable())?;
        result
    })
    .await
    .map_err(|_| unavailable())?
}

fn variant_for(profile: &str, backend: &str) -> Option<&'static str> {
    match (profile, backend) {
        (TEST_PROFILE, "mock") => Some("mock"),
        (TEST_PROFILE, "torch-cpu-test") => Some("cpu-test"),
        (TEST_PROFILE, "mlx") => Some("mlx-test"),
        (OFFICIAL_PROFILE, "cuda") => Some("cuda-nf4"),
        (OFFICIAL_PROFILE, "mlx") => Some("mlx-4bit"),
        _ => None,
    }
}

pub(super) fn adapter(profile: &str, length: u64) -> Value {
    if profile == TEST_PROFILE {
        json!({"layers":2,"targets":{"q_proj":[64,64],"v_proj":[64,32]},"rank":4,"alpha":8,"max_length":length})
    } else {
        json!({"layers":26,"targets":{"q_proj":[3072,4096],"v_proj":[3072,1024]},"rank":8,"alpha":16,"max_length":length})
    }
}

pub(super) fn architecture_matches(profile: &str, a: &Value) -> bool {
    if profile == TEST_PROFILE {
        return a["num_hidden_layers"] == 2 && a["hidden_size"] == 64;
    }
    let count = |key: &str| {
        a[key]
            .as_u64()
            .and_then(|heads| heads.checked_mul(a["head_dim"].as_u64()?))
    };
    a["model_type"] == "ministral3"
        && a["num_hidden_layers"] == 26
        && a["hidden_size"] == 3072
        && count("num_attention_heads") == Some(4096)
        && count("num_key_value_heads") == Some(1024)
}

pub(super) fn python_error(e: kvalah_python::Error) -> ApiError {
    bridge_error(KvalahError::new(
        e.code().parse().unwrap_or(ErrorCode::Unavailable),
        format!("Python Sidecar: {}", e.code()),
    ))
}

pub(super) fn moment(monotonic: Instant) -> Moment {
    let wall_ms = clock();
    Moment {
        wall_ms,
        monotonic_ms: monotonic.elapsed().as_millis() as u64,
        day: (wall_ms / 86_400_000) as u32,
        minute: ((wall_ms / 60_000) % 1440) as u16,
    }
}

pub(super) fn local_governor(
    app_path: &Path,
    policy: Policy,
    sensors: Sensors,
    paused: bool,
) -> ApiResult<Governor> {
    let directory = Directory::open(app_path).map_err(bridge_error)?;
    let ledger = directory
        .read(LEDGER, 4096)
        .map_err(bridge_error)?
        .map(|bytes| serde_json::from_slice(&bytes))
        .transpose()
        .map_err(|_| invalid())?
        .unwrap_or_else(Ledger::default);
    let mut governor = Governor::new(policy, ledger).map_err(bridge_error)?;
    governor
        .bind_budget(Arc::new(crate::ownership::budget::Account(
            app_path.to_owned(),
            "desktop".into(),
        )))
        .map_err(bridge_error)?;
    governor.set_sensors(sensors);
    governor.pause_locally(paused);
    Ok(governor)
}

pub(super) fn offload_admission(
    compute: &DesktopCompute,
    app: &App,
    prefs: &Preferences,
) -> ApiResult<()> {
    let policy = &prefs.policy;
    if policy.strict_activity || policy.gpu_target_pct == 0 || policy.cpu_target_pct == 0 {
        return Err(ApiError::blocked("RESOURCE_DENIED"));
    }
    // Offload uses a local inference provider. The default or unconfigured
    // training variant does not select fixture sensors or require Python.
    let fixture = compute.fixture_mode && prefs.setup.profile_id == TEST_PROFILE;
    if !fixture {
        super::host::require_game(policy)?;
    }
    let mut observer = compute
        .offload_observer
        .lock()
        .map_err(|_| ApiError::internal())?;
    if observer.is_none() {
        *observer = Some((
            Instant::now(),
            local_governor(
                &app.profile,
                policy.clone(),
                Sensors::default(),
                prefs.participation.paused,
            )?,
        ));
    }
    let (started, governor) = observer.as_mut().ok_or_else(ApiError::internal)?;
    if governor.policy() != policy {
        let rev = governor.policy().revision;
        governor
            .set_policy(policy.clone(), rev)
            .map_err(bridge_error)?;
        if governor.policy() != policy {
            return Err(ApiError::blocked("RESOURCE_DENIED"));
        }
    }
    governor.pause_locally(prefs.participation.paused);
    let (sample, source) = if fixture {
        let sensors = compute
            .fixture(app)?
            .worker
            .and_then(|worker| worker.sensors)
            .unwrap_or_default();
        (Ok(measured_for_job(sensors)), "fixture")
    } else {
        (platform_sensors(), platform_sensor_source())
    };
    if let Some(grant) = &compute.interactive {
        let workspace = &app.offload.as_ref().ok_or_else(invalid)?.binding;
        governor.set_sensors(sample?);
        let decision = governor.interactive(
            moment(*started),
            &compute.local_session,
            workspace,
            kvalah_governor::interactive::Operation::InteractiveOffload,
            grant,
        );
        return if decision.run {
            Ok(())
        } else {
            Err(ApiError::blocked("RESOURCE_DENIED"))
        };
    }
    admission(
        governor,
        *started,
        Phase::Preflight,
        sample,
        source,
        policy.ram_reserve_bytes(),
    )
}

pub(super) fn save_ledger(app_path: &Path, governor: &Governor) -> ApiResult<()> {
    if governor.budget_fault() {
        return Err(unavailable());
    }
    let dir = Directory::open(app_path).map_err(bridge_error)?;
    let lock = dir.lock_file(".local-ledger-lock").map_err(bridge_error)?;
    lock.lock().map_err(|_| unavailable())?;
    let mut next = governor.ledger().clone();
    if let Some(bytes) = dir.read(LEDGER, 4096).map_err(bridge_error)? {
        let old: Ledger = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if old.day > next.day {
            return Err(unavailable());
        }
        if old.day == next.day {
            next.wall_ms = next.wall_ms.max(old.wall_ms);
            next.cpu_ms = next.cpu_ms.max(old.cpu_ms);
            next.gpu_ms = next.gpu_ms.max(old.gpu_ms);
            next.bytes = next.bytes.max(old.bytes);
            next.lan_bytes = next.lan_bytes.max(old.lan_bytes);
            next.wan_bytes = next.wan_bytes.max(old.wan_bytes);
        }
    }
    dir.replace(
        LEDGER,
        &serde_json::to_vec(&next).map_err(|_| ApiError::internal())?,
    )
    .map_err(bridge_error)
}

pub(super) fn verify_policy(governor: &mut Governor, when: Moment, phase: Phase) -> ApiResult<()> {
    let decision = governor.decide(when, phase, true, None);
    if decision.run {
        Ok(())
    } else {
        Err(bridge_error(KvalahError::new(
            ErrorCode::Paused,
            format!("Governor: {:?}", decision.reason),
        )))
    }
}

#[derive(Clone)]
pub(super) struct LocalContext {
    pub path: PathBuf,
    pub root: PathBuf,
    pub version: String,
    pub policy: Policy,
    sampler: Arc<dyn Fn() -> ApiResult<Sensors> + Send + Sync>,
    sensor_source: &'static str,
    pub test: bool,
    pub paused: bool,
    resource_wait: Duration,
}

impl LocalContext {
    pub fn new(compute: &DesktopCompute, app: &App, prefs: &Preferences) -> ApiResult<Self> {
        let test = prefs.setup.profile_id == TEST_PROFILE;
        let (source, sampler): (_, Arc<dyn Fn() -> ApiResult<Sensors> + Send + Sync>) = if test {
            let fixture = compute
                .fixture(app)?
                .worker
                .and_then(|w| w.sensors)
                .unwrap_or_default();
            (
                "fixture",
                Arc::new(move || Ok(measured_for_job(fixture.clone()))),
            )
        } else {
            (platform_sensor_source(), Arc::new(platform_sensors))
        };
        Ok(Self {
            path: app.profile.clone(),
            root: python_root(app)?,
            version: app.version.clone(),
            policy: prefs.policy.clone(),
            sampler,
            sensor_source: source,
            test,
            paused: prefs.participation.paused,
            resource_wait: Duration::ZERO,
        })
    }

    pub(super) fn for_background_setup(mut self) -> Self {
        // The connected Worker may briefly own the same lease for its runtime probe.
        self.resource_wait = Self::LOCAL_HANDOFF;
        self
    }

    const LOCAL_HANDOFF: Duration = Duration::from_secs(5);

    fn begin_local_work(
        &self,
        workload: Workload,
        governed: bool,
        cancel: &CancellationToken,
    ) -> ApiResult<(Lease, Governor, Instant)> {
        let admit = |started| {
            let mut governor = local_governor(
                &self.path,
                self.policy.clone(),
                Sensors::default(),
                self.paused,
            )?;
            if governed {
                self.admit(&mut governor, started, Phase::Preflight)?;
            }
            Ok(governor)
        };
        let started = Instant::now();
        let governor = admit(started)?;
        // A connected Worker fences its claim poll as Training even between rounds.
        // Wait only on the live lock, never on a retained durable owner. This happens
        // before dispatch, so neither HTTP nor the evaluation, import or PEFT
        // export is retried. No background Training permit is issued here.
        let wait = if governed && matches!(workload, Workload::Evaluation | Workload::ModelLoading)
        {
            self.resource_wait.max(Self::LOCAL_HANDOFF)
        } else {
            self.resource_wait
        };
        let (lease, waited) = take_preparation_lease(&self.path, workload, cancel, wait)?;
        let (governor, started) = if waited && !cancel.is_cancelled() {
            // Load the latest ledger and sample again after the previous owner released.
            // Waiting for the resource does not count as active compute time.
            let started = Instant::now();
            let governor = match admit(started) {
                Ok(governor) => governor,
                Err(error) => {
                    lease.quiesced().map_err(|_| unavailable())?;
                    return Err(error);
                }
            };
            (governor, started)
        } else {
            (governor, started)
        };
        if cancel.is_cancelled() {
            lease.quiesced().map_err(|_| unavailable())?;
            return Err(domain(
                ErrorCode::Stopped,
                "Preparation cancelled before execution",
            ));
        }
        Ok((lease, governor, started))
    }

    pub fn sample(&self) -> ApiResult<Sensors> {
        (self.sampler)()
    }

    pub fn check_activity_support(&self) -> ApiResult<()> {
        if self.test {
            return Ok(());
        }
        super::host::require_game(&self.policy)
    }

    pub fn with_sampler(
        mut self,
        source: &'static str,
        sampler: impl Fn() -> ApiResult<Sensors> + Send + Sync + 'static,
    ) -> Self {
        self.sensor_source = source;
        self.sampler = Arc::new(sampler);
        self
    }

    pub(super) fn admit(
        &self,
        governor: &mut Governor,
        started: Instant,
        phase: Phase,
    ) -> ApiResult<()> {
        admission(
            governor,
            started,
            phase,
            self.sample(),
            self.sensor_source,
            self.policy.ram_reserve_bytes(),
        )
    }

    pub fn config(&self, python: PathBuf) -> ApiResult<PythonConfig> {
        let mut config = PythonConfig::new(python, self.root.clone());
        config.threads = self
            .policy
            .cpu_threads(std::thread::available_parallelism().map_or(1, |n| n.get() as u32))
            .min(256) as usize;
        config.test_backend = self.test;
        if self.test && cfg!(unix) {
            config.test_unix_guard = Some(std::env::current_exe().map_err(|_| unavailable())?);
        }
        Ok(config)
    }
}

fn platform_sensor_source() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "apple_unified_memory"
    } else if cfg!(windows) {
        "windows_host_ram"
    } else {
        "platform_unavailable"
    }
}

#[cfg(test)]
#[test]
fn admission_uses_the_new_stage_sample_and_retains_failure_reasons() {
    let policy = Policy {
        only_idle: false,
        only_ac: true,
        pause_on_games: false,
        pause_on_local_ai: false,
        ..Policy::default()
    };
    let reserve = policy.ram_reserve_bytes();
    let mut governor = Governor::new(policy, Ledger::default()).unwrap();
    let now = Moment {
        wall_ms: 60_000,
        monotonic_ms: 60_000,
        day: 1,
        minute: 60,
    };
    let sample = |observed, available, battery| Sensors {
        ram_available_bytes: Some(available),
        ram_observed_at: Some(observed),
        on_battery: Some(battery),
        ..Sensors::default()
    };
    let check = |governor: &mut Governor, input| {
        apply_admission_sample(governor, now, Phase::Preflight, input, "fixture", reserve)
    };
    let (result, stale) = check(&mut governor, Ok(sample(39_999, reserve + 1, false)));
    assert!(
        result
            .unwrap_err()
            .detail
            .unwrap()
            .contains("SensorUnavailableMemory")
    );
    assert_eq!(stale["state"], "stale");
    let (result, fresh) = check(&mut governor, Ok(sample(59_999, reserve + 1, false)));
    assert!(result.is_ok());
    assert_eq!(fresh["sample_age_ms"], 1);
    let (result, _) = check(&mut governor, Ok(sample(60_000, reserve - 1, false)));
    assert!(result.unwrap_err().detail.unwrap().contains("LowMemory"));
    let (result, _) = check(&mut governor, Ok(sample(60_000, reserve + 1, true)));
    assert!(result.unwrap_err().detail.unwrap().contains("OnBattery"));
    let (result, failed) = check(
        &mut governor,
        Err(domain(ErrorCode::MemoryTelemetry, "fixture sensor failed")),
    );
    assert_eq!(result.unwrap_err().code, Some("MEMORY_TELEMETRY"));
    assert_eq!(failed["state"], "failed");
}

fn platform_sensors() -> ApiResult<Sensors> {
    #[cfg(windows)]
    return super::windows_preflight::host_sensors();
    #[cfg(not(windows))]
    {
        let mut sensors = super::host::activity();
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            super::mlx_preflight::Memory::sample()?.install(&mut sensors);
        }
        Ok(sensors)
    }
}

fn admission(
    governor: &mut Governor,
    started: Instant,
    phase: Phase,
    sample: ApiResult<Sensors>,
    source: &str,
    reserve: u64,
) -> ApiResult<()> {
    let (decision, diagnostics) =
        apply_admission_sample(governor, moment(started), phase, sample, source, reserve);
    if std::env::var_os("KVALAH_ADMISSION_TRACE").is_some() {
        eprintln!(
            "{}",
            json!({"event":"preparation_admission","memory":diagnostics})
        );
    }
    decision
}

fn apply_admission_sample(
    governor: &mut Governor,
    when: Moment,
    phase: Phase,
    sample: ApiResult<Sensors>,
    source: &str,
    reserve: u64,
) -> (ApiResult<()>, Value) {
    let (observed, available, battery) = sample
        .as_ref()
        .map(|value| {
            (
                value.ram_observed_at,
                value.ram_available_bytes,
                value.on_battery,
            )
        })
        .unwrap_or_default();
    let age = observed.and_then(|at| when.wall_ms.checked_sub(at));
    let state = match (sample.is_ok(), available, age) {
        (false, _, _) => "failed",
        (true, Some(_), Some(age)) if age > 20_000 => "stale",
        (true, Some(_), Some(_)) => "fresh",
        _ => "missing",
    };
    let diagnostic = json!({"source":source,"state":state,"observed_at":observed,
        "sample_age_ms":age,"available_bytes":available,"reserve_bytes":reserve,"on_battery":battery});
    let mut result = sample.and_then(|sensors| {
        governor.set_sensors(sensors);
        verify_policy(governor, when, phase)
    });
    if let Err(error) = &mut result {
        error.diagnostics = Some(diagnostic.clone());
    }
    (result, diagnostic)
}

fn measured_for_job(mut sensors: Sensors) -> Sensors {
    sensors.ram_observed_at = sensors.ram_available_bytes.map(|_| clock());
    sensors
}

pub(super) fn wait(
    supervisor: &Supervisor,
    mut request: PythonRequest,
    cancel: &CancellationToken,
    mut permit: impl FnMut(u64) -> ApiResult<()>,
) -> ApiResult<Value> {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            request.cancel();
            return Err(domain(
                ErrorCode::Stopped,
                "Local Sidecar operation cancelled or timed out",
            ));
        }
        for event in supervisor.take_events() {
            if event["id"] == request.id && event["type"] == "permit_request" {
                let step = event["step"].as_u64().ok_or_else(invalid)?;
                permit(step)?;
                request.permit_step(step).map_err(python_error)?;
            }
        }
        if let Some(result) = request.try_reply() {
            return result.map_err(python_error);
        }
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn take_preparation_lease(
    path: &Path,
    workload: Workload,
    cancel: &CancellationToken,
    wait: Duration,
) -> ApiResult<(Lease, bool)> {
    let deadline = Instant::now() + wait;
    let mut waited = false;
    loop {
        if cancel.is_cancelled() {
            return Err(domain(
                ErrorCode::Stopped,
                "Preparation cancelled before execution",
            ));
        }
        match Lease::take(path, workload) {
            Ok(lease) => return Ok((lease, waited)),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                waited = true;
                std::thread::sleep(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(25)),
                );
            }
            // An unconfirmed durable owner and other acquisition errors are not transient.
            Err(_) => {
                return Err(domain(
                    ErrorCode::Conflict,
                    "Could not obtain exclusive Desktop resource ownership",
                ));
            }
        }
    }
}

#[cfg(test)]
#[test]
fn preparation_ledger_stale_checkpoint_never_refunds_or_clears_usage() {
    let dir = tempfile::tempdir().unwrap();
    let initial = local_governor(dir.path(), Policy::default(), Sensors::default(), false)
        .unwrap_or_else(|_| panic!("initial"));
    let mut writer = local_governor(dir.path(), Policy::default(), Sensors::default(), false)
        .unwrap_or_else(|_| panic!("second"));
    writer.account(moment(Instant::now()), 40, 12, 10, 123, None);
    save_ledger(dir.path(), &writer).unwrap_or_else(|_| panic!("persist"));
    // A snapshot from a previous day can be rejected outright.
    let _ = save_ledger(dir.path(), &initial);
    let current = local_governor(dir.path(), Policy::default(), Sensors::default(), false)
        .unwrap_or_else(|_| panic!("reopen"));
    let l = current.ledger();
    assert_eq!((l.wall_ms, l.cpu_ms, l.gpu_ms, l.bytes), (40, 10, 12, 123));
    let stale = Governor::new(
        Policy::default(),
        Ledger {
            day: l.day,
            ..Ledger::default()
        },
    )
    .unwrap();
    save_ledger(dir.path(), &stale).unwrap_or_else(|_| panic!("same day"));
    let latest = local_governor(dir.path(), Policy::default(), Sensors::default(), false)
        .unwrap_or_else(|_| panic!("reload"));
    let l = latest.ledger();
    assert_eq!((l.wall_ms, l.cpu_ms, l.gpu_ms, l.bytes), (40, 10, 12, 123));
}

#[cfg(test)]
#[test]
fn preparation_wait_does_not_replace_an_unconfirmed_owner() {
    let dir = tempfile::tempdir().unwrap();
    let owner = Lease::take(dir.path(), Workload::ModelLoading).unwrap();
    let fence = dir.path().join("resource-ownership.json");
    let durable = std::fs::read(&fence).unwrap();
    let stop = CancellationToken::new();
    stop.cancel();
    let error = take_preparation_lease(
        dir.path(),
        Workload::ModelLoading,
        &stop,
        Duration::from_secs(5),
    )
    .err()
    .unwrap();
    assert_eq!(error.code, Some("STOPPED"));

    let stop = CancellationToken::new();
    let error = take_preparation_lease(dir.path(), Workload::ModelLoading, &stop, Duration::ZERO)
        .err()
        .unwrap();
    assert_eq!(error.code, Some("CONFLICT"));
    drop(owner);
    let error = take_preparation_lease(
        dir.path(),
        Workload::ModelLoading,
        &stop,
        Duration::from_secs(5),
    )
    .err()
    .unwrap();
    assert_eq!(error.code, Some("CONFLICT"));
    assert_eq!(std::fs::read(fence).unwrap(), durable);
}

#[cfg(test)]
#[test]
fn preparation_rechecks_governor_after_waiting_for_ownership() {
    recheck_after_worker_poll(Workload::ModelLoading, false);
}

#[cfg(test)]
#[test]
fn preparation_evaluation_cancel_keeps_worker_generation() {
    let dir = tempfile::tempdir().unwrap();
    let owner = Lease::take(dir.path(), Workload::Training).unwrap();
    let fence = dir.path().join("resource-ownership.json");
    let saved = std::fs::read(&fence).unwrap();
    let token = CancellationToken::new();
    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            take_preparation_lease(
                dir.path(),
                Workload::Evaluation,
                &token,
                LocalContext::LOCAL_HANDOFF,
            )
        });
        std::thread::sleep(Duration::from_millis(60));
        token.cancel();
        let error = waiter.join().unwrap().err().unwrap();
        assert_eq!(error.code, Some("STOPPED"));
    });
    assert_eq!(std::fs::read(fence).unwrap(), saved);
    owner.quiesced().unwrap();
}

#[cfg(test)]
#[test]
fn preparation_evaluation_during_worker_poll_rechecks_memory() {
    recheck_after_worker_poll(Workload::Evaluation, false);
}

#[cfg(test)]
#[test]
fn preparation_peft_export_during_worker_poll_gets_next_generation() {
    recheck_after_worker_poll(Workload::ModelLoading, true);
}

#[cfg(test)]
#[test]
fn preparation_evaluation_during_worker_poll_gets_next_generation() {
    recheck_after_worker_poll(Workload::Evaluation, true);
}

#[cfg(test)]
fn recheck_after_worker_poll(request: Workload, enough: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let owner = Lease::take(dir.path(), Workload::Training).unwrap();
    let (sampled, initial_sample) = mpsc::channel();
    let samples = Arc::new(AtomicUsize::new(0));
    let sampler_calls = samples.clone();
    let policy = Policy {
        only_idle: false,
        only_ac: true,
        pause_on_games: false,
        pause_on_local_ai: false,
        ..Policy::default()
    };
    let reserve = policy.ram_reserve_bytes();
    let context = LocalContext {
        path: dir.path().to_path_buf(),
        root: dir.path().to_path_buf(),
        version: String::new(),
        policy,
        sampler: Arc::new(move || {
            let first = sampler_calls.fetch_add(1, Ordering::SeqCst) == 0;
            if first {
                sampled.send(()).unwrap();
            }
            Ok(Sensors {
                ram_available_bytes: Some(if first || enough {
                    reserve + 1
                } else {
                    reserve - 1
                }),
                ram_observed_at: Some(moment(Instant::now()).wall_ms),
                on_battery: Some(false),
                ..Sensors::default()
            })
        }),
        sensor_source: "fixture",
        test: true,
        paused: false,
        resource_wait: Duration::ZERO,
    };
    let context = if request == Workload::ModelLoading && !enough {
        context.for_background_setup()
    } else {
        context
    };

    let result = std::thread::scope(|scope| {
        let preparation =
            scope.spawn(|| context.begin_local_work(request, true, &CancellationToken::new()));
        initial_sample.recv_timeout(Duration::from_secs(3)).unwrap();
        // Keep ownership through the first polling interval after admission.
        std::thread::sleep(Duration::from_millis(125));
        owner.quiesced().unwrap();
        preparation.join().unwrap()
    });
    if enough {
        let (lease, _, _) =
            result.unwrap_or_else(|e| panic!("expected local lease, got {:?}", e.code));
        let fence: Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("resource-ownership.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(fence["generation"], 2);
        assert_eq!(fence["owner"], serde_json::to_value(request).unwrap());
        lease.quiesced().unwrap();
    } else {
        let error = result
            .err()
            .expect("the changed memory sample must deny the work");
        assert!(
            error
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("LowMemory")),
            "wrong rejection {:?}",
            error.code
        );
    }
    assert_eq!(samples.load(Ordering::SeqCst), 2);
    // Admission denial after acquisition must return the lease normally.
    Lease::take(dir.path(), Workload::ModelLoading)
        .unwrap()
        .quiesced()
        .unwrap();
}

pub(super) async fn run_local<T: Send + 'static>(
    context: LocalContext,
    config: PythonConfig,
    workload: Workload,
    governed: bool,
    cancel: CancellationToken,
    action: impl FnOnce(&Supervisor, &mut Governor, Instant, &CancellationToken) -> ApiResult<T>
    + Send
    + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return Err(domain(ErrorCode::Stopped, "Preparation cancelled"));
        }
        let (lease, mut governor, started) =
            context.begin_local_work(workload, governed, &cancel)?;
        if workload == Workload::Training {
            super::mlx_preflight::trace(started, "supervisor_spawn", json!({"state":"start"}));
        }
        let supervisor = match Supervisor::spawn(config) {
            Ok(s) => s,
            Err(e) => {
                if governed {
                    governor.settle_local_elapsed(moment(started));
                    save_ledger(&context.path, &governor)?;
                }
                lease.quiesced().map_err(|_| unavailable())?;
                return Err(python_error(e));
            }
        };
        if workload == Workload::Training {
            super::mlx_preflight::trace(started, "supervisor_spawn", json!({"state":"end"}));
        }
        let result = action(&supervisor, &mut governor, started, &cancel);
        let cleanup = supervisor.shutdown(Duration::from_secs(2));
        if workload == Workload::Training {
            super::mlx_preflight::trace(
                started,
                "supervisor_cleanup",
                json!({"ok":cleanup.is_ok()}),
            );
        }
        if governed {
            governor.settle_local_elapsed(moment(started));
            save_ledger(&context.path, &governor)?;
        }
        cleanup.map_err(python_error)?;
        lease.quiesced().map_err(|_| unavailable())?;
        result
    })
    .await
    .map_err(|_| unavailable())?
}

pub(super) async fn probe(
    context: LocalContext,
    python: PathBuf,
    backend: String,
    cancel: CancellationToken,
) -> ApiResult<Runtime> {
    if !(matches!(backend.as_str(), "cuda" | "mlx")
        || context.test && matches!(backend.as_str(), "mock" | "torch-cpu-test"))
    {
        return Err(invalid());
    }
    kvalah_platform::interpreter(&python).map_err(|_| {
        domain(
            ErrorCode::RuntimeRequired,
            "Choose an absolute Python interpreter",
        )
    })?;
    let config = context.config(python.clone())?;
    let version = context.version.clone();
    let root = context.root.join("kvalah_compute");
    run_local(
        context,
        config,
        Workload::ModelLoading,
        false,
        cancel,
        move |sidecar, _, _, stop| {
            let response = wait(
                sidecar,
                sidecar
                    .begin("probe", json!({"backend":backend}))
                    .map_err(python_error)?,
                stop,
                |_| Err(invalid()),
            )?;
            let expected = identity::hash_package(&root).map_err(|_| unavailable())?;
            let info = identity::checked_probe(
                &response,
                python.to_str().ok_or_else(invalid)?,
                &backend,
                &version,
            )
            .filter(|_| response["package_sha256"] == expected)
            .ok_or_else(|| {
                domain(
                    if response["backend_ok"] == true {
                        ErrorCode::RuntimeMismatch
                    } else {
                        ErrorCode::RuntimeRequired
                    },
                    "Backend probe or Sidecar fingerprint did not match",
                )
            })?;
            Ok(Runtime {
                python,
                backend,
                probe: response,
                checked_at: clock(),
                checked_app_version: version,
                verification: info,
            })
        },
    )
    .await
}

pub(super) async fn verify_model(
    context: LocalContext,
    setup: &Setup,
    path: PathBuf,
    selected: Option<&str>,
    cancel: CancellationToken,
) -> ApiResult<Model> {
    let runtime = setup
        .runtime
        .as_ref()
        .ok_or_else(|| domain(ErrorCode::RuntimeRequired, "Verify the runtime first"))?;
    let variant = variant_for(&setup.profile_id, &runtime.backend)
        .filter(|id| selected.is_none_or(|selected| selected == *id))
        .ok_or_else(invalid)?;
    let config = context.config(runtime.python.clone())?;
    let profile = setup.profile_id.clone();
    run_local(
        context,
        config,
        Workload::ModelLoading,
        true,
        cancel,
        move |sidecar, _, _, stop| {
            let value = wait(
                sidecar,
                sidecar
                    .begin_model_verification(&path)
                    .map_err(python_error)?,
                stop,
                |_| Err(invalid()),
            )?;
            let files = value["files"]
                .as_array()
                .filter(|files| !files.is_empty() && files.len() <= 512)
                .ok_or_else(invalid)?
                .clone();
            let model_path = path.canonicalize().map_err(|_| invalid())?;
            let arch = value["architecture"].clone();
            Ok(Model {
                model_dir: model_path,
                variant_id: variant.into(),
                files_digest: digest(&value, "files_digest")?,
                files: files.len(),
                file_list: files,
                total_bytes: value["total_bytes"].as_u64().ok_or_else(invalid)?,
                architecture_ok: architecture_matches(&profile, &arch),
                architecture: arch,
                quantization: value["quantization"].clone(),
                pinned: super::model_assets::pin(&profile, variant),
                provenance: "unverified".into(),
                provenance_check: Value::Null,
                verified_at: clock(),
            })
        },
    )
    .await
}

pub(super) async fn preflight(
    context: LocalContext,
    setup: &Setup,
    length: u64,
    cancel: CancellationToken,
) -> ApiResult<Value> {
    if !matches!(length, 256 | 512) {
        return Err(invalid());
    }
    let runtime = setup
        .runtime
        .as_ref()
        .ok_or_else(|| domain(ErrorCode::RuntimeRequired, "Verify the runtime first"))?
        .clone();
    let model = setup
        .model
        .as_ref()
        .filter(|model| {
            model.architecture_ok
                && variant_for(&setup.profile_id, &runtime.backend) == Some(&model.variant_id)
        })
        .ok_or_else(|| domain(ErrorCode::ModelRequired, "Verify a compatible model first"))?
        .clone();
    #[cfg(windows)]
    if runtime.backend == "cuda" && !context.test {
        return super::windows_preflight::prepare(
            context,
            runtime,
            model,
            decode(json!({"max_length":length,"rank":8,"alpha":16,"layers":[12,13,14,15]}))?,
            cancel,
        )
        .await;
    }
    if !matches!(runtime.backend.as_str(), "mock" | "torch-cpu-test") {
        return Err(domain(
            ErrorCode::MemoryTelemetry,
            "GPU preflight requires live platform sensors in this native profile",
        ));
    }
    let config = context.config(runtime.python.clone())?;
    let task = adapter(&setup.profile_id, length);
    run_local(
        context,
        config,
        Workload::ModelLoading,
        true,
        cancel,
        move |sidecar, governor, started, stop| {
            let request = sidecar
                .begin_preflight(
                    &model.model_dir,
                    &runtime.backend,
                    model.files_digest,
                    model.architecture["vocab_size"].as_u64(),
                    task,
                )
                .map_err(python_error)?;
            let mut measured = wait(sidecar, request, stop, |_| {
                verify_policy(governor, moment(started), Phase::Preflight)
            })?;
            measured["files_digest"] = json!(model.files_digest);
            measured["backend"] = json!(runtime.backend);
            measured["fingerprint"] = runtime.verification["fingerprint"].clone();
            measured["at"] = json!(clock());
            Ok(measured)
        },
    )
    .await
}

fn find_models(root: &Path, output: &mut Vec<PathBuf>) {
    if let Ok(root) = Directory::open(root)
        && let Ok(entries) = root.entries()
    {
        for (name, kind) in entries.into_iter().take(128) {
            if kind == "directory"
                && !name.ends_with(".partial")
                && let Ok(dir) = root.child(&name, false)
                && dir.read("config.json", 1 << 20).is_ok_and(|x| x.is_some())
            {
                // Actual paths are assembled from configured trusted roots by candidates().
                output.push(PathBuf::from(name));
            }
        }
    }
}

pub(super) fn candidates(
    compute: &DesktopCompute,
    app: &App,
    setup: &Setup,
) -> ApiResult<(Vec<PathBuf>, Vec<PathBuf>)> {
    let fixture = compute.fixture(app)?.worker;
    let mut runtimes = setup
        .runtime
        .as_ref()
        .map(|r| vec![r.python.clone()])
        .unwrap_or_default();
    let mut models = setup
        .model
        .as_ref()
        .map(|m| vec![m.model_dir.clone()])
        .unwrap_or_default();
    if let Some(fixture) = fixture {
        if !runtimes.contains(&fixture.python) {
            runtimes.push(fixture.python);
        }
        if let Some(model) = fixture.model_dir
            && !models.contains(&model)
        {
            models.push(model);
        }
    }
    let mut names = Vec::new();
    let root = app.profile.join("models");
    find_models(&root, &mut names);
    for name in names {
        let dir = root.join(name);
        if !models.contains(&dir) {
            models.push(dir);
        }
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .map(|p| p.join("kvalah-compute"));
    if setup.profile_id == OFFICIAL_PROFILE
        && let Some(home) = home
    {
        let interpreter = venv_python(&home.join(".venv"));
        if !runtimes.contains(&interpreter) {
            runtimes.push(interpreter);
        }
        let root = home.join("models");
        let mut paths = Vec::new();
        find_models(&root, &mut paths);
        for dir in paths.into_iter().map(|path| root.join(path)) {
            if !models.contains(&dir) {
                models.push(dir);
            }
        }
    }
    let managed = app.profile.join("runtimes");
    if let Ok(dir) = Directory::open(&managed)
        && let Ok(entries) = dir.entries()
    {
        for (name, kind) in entries.into_iter().take(32) {
            if kind == "directory" {
                runtimes.push(venv_python(&managed.join(name)));
            }
        }
    }
    runtimes.retain(|r| kvalah_platform::interpreter(r).is_ok());
    models.retain(|m| m.is_absolute() && m.join("config.json").is_file());
    Ok((runtimes, models))
}

impl DesktopCompute {
    pub(super) fn detect(&self, app: &App, prefs: &Preferences) -> ApiResult<Value> {
        let (runtimes, models) = candidates(self, app, &prefs.setup)?;
        let host = kvalah_platform::host_sensors().map_err(|_| unavailable())?;
        let platform = match host.os {
            "windows" => "win32",
            "macos" => "darwin",
            x => x,
        };
        let arch = match host.arch {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            x => x,
        };
        Ok(
            json!({"platform":platform,"arch":arch,"cpu_threads":host.cpu_threads,"disk_bytes":super::participation::disk_available(app),
            "ram_bytes":null,"gpu":null,"existing_runtime":!runtimes.is_empty(),"existing_model":!models.is_empty(),"runtime_candidates":runtimes,"model_candidates":models}),
        )
    }

    pub(super) async fn configure(
        &self,
        app: &App,
        state: &mut Inner,
        route: &str,
        input: Value,
    ) -> ApiResult<()> {
        if state.setup_job.is_some() {
            return Err(domain(
                ErrorCode::Conflict,
                "Cancel the active setup before replacing its settings",
            ));
        }
        let mut prefs = state.preferences.clone();
        let ctx = LocalContext::new(self, app, &prefs)?;
        let setup = &mut prefs.setup;
        let stop = app.shutdown.child_token();
        match route {
            "profile" => {
                let profile = string(&input, "profile_id")?;
                if !matches!(profile, TEST_PROFILE | OFFICIAL_PROFILE) {
                    return Err(invalid());
                }
                if profile != setup.profile_id {
                    state.stop_worker().await.map_err(|_| unavailable())?;
                    *setup = Setup {
                        profile_id: profile.into(),
                        ..Setup::default()
                    };
                }
            }
            "runtime" => {
                let python: PathBuf = decode(input["python"].clone())?;
                let backend = input["backend"]
                    .as_str()
                    .unwrap_or(if cfg!(target_os = "macos") {
                        "mlx"
                    } else {
                        "cuda"
                    })
                    .to_owned();
                if variant_for(&setup.profile_id, &backend).is_none() {
                    return Err(invalid());
                }
                state.stop_worker().await.map_err(|_| unavailable())?;
                let observed = probe(ctx, python, backend, stop).await?;
                if setup
                    .runtime
                    .as_ref()
                    .is_none_or(|prior| prior.verification != observed.verification)
                {
                    setup.preflight = Value::Null;
                    if setup.model.as_ref().is_some_and(|model| {
                        variant_for(&setup.profile_id, &observed.backend)
                            != Some(model.variant_id.as_str())
                    }) {
                        setup.model = None;
                    }
                }
                setup.runtime = Some(observed);
            }
            "model" => {
                ctx.check_activity_support()?;
                state.stop_worker().await.map_err(|_| unavailable())?;
                let path: PathBuf = decode(input["model_dir"].clone())?;
                let model =
                    verify_model(ctx, setup, path, input["variant_id"].as_str(), stop).await?;
                setup.model = Some(model);
                setup.preflight = Value::Null;
            }
            "preflight" => {
                if prefs.participation.link.is_some() && !prefs.participation.has_consent() {
                    return Err(domain(
                        ErrorCode::ConsentRequired,
                        "Accept the active project's consent before preflight",
                    ));
                }
                state.stop_worker().await.map_err(|_| unavailable())?;
                let length = input
                    .get("max_length")
                    .map(|v| v.as_u64().ok_or_else(invalid))
                    .transpose()?
                    .unwrap_or(256);
                setup.preflight = preflight(ctx, setup, length, stop).await?;
            }
            "evaluation/profile" => {
                let context: u16 = decode(input["context"].clone())?;
                if !matches!(context, 256 | 512) || !self.evaluation_preview() {
                    return Err(invalid());
                }
                if context != setup.evaluation_context {
                    state.stop_worker().await.map_err(|_| unavailable())?;
                    setup.evaluation_context = context;
                }
            }
            "model/local-conversion" => {
                ctx.check_activity_support()?;
                state.stop_worker().await.map_err(|_| unavailable())?;
                let (output, hash, proof) =
                    super::mlx_conversion::verify_import(app, &setup.profile_id, input).await?;
                let mut model = verify_model(ctx, setup, output, Some("mlx-4bit"), stop).await?;
                if model.files_digest != hash || !model.architecture_ok {
                    return Err(domain(
                        ErrorCode::ModelUnverified,
                        "The checked model inventory differs from the conversion",
                    ));
                }
                model.provenance_check = proof;
                model.provenance = "locally_attested".into();
                setup.model = Some(model);
                setup.preflight = Value::Null;
            }
            "model/provenance" => {
                let model = setup.model.as_mut().ok_or_else(|| {
                    domain(ErrorCode::ModelRequired, "Verify the local model first")
                })?;
                super::model_assets::check_provenance(model, &setup.profile_id, stop).await?;
                if self.evaluation_preview() {
                    state.stop_worker().await.map_err(|_| unavailable())?;
                }
            }
            _ => return Err(invalid()),
        }
        Self::save(app, &prefs)?;
        state.preferences = prefs;
        self.reconcile_participation(app, state).await
    }
}
