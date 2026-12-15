use super::transfer::SensorSource;
use super::*;
use kvalah_core::ErrorCode;
use kvalah_worker::ExecutionPermit;

const TERMS: &str = "kc2-consent-2026-11-1";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Link {
    pub endpoint: String,
    pub project_id: String,
    pub fingerprint: String,
    pub device_id: DeviceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) worker_scope: Option<Sha256Digest>,
}

impl From<&Enrollment> for Link {
    fn from(link: &Enrollment) -> Self {
        Self {
            endpoint: link.origin.trim_end_matches('/').to_owned(),
            project_id: link.project.clone(),
            fingerprint: link.pin.clone(),
            device_id: link.device.clone(),
            worker_scope: None,
        }
    }
}

impl Link {
    pub(super) fn scoped(enrollment: &Enrollment, worker_scope: Option<Sha256Digest>) -> Self {
        Self {
            worker_scope,
            ..Self::from(enrollment)
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Consent {
    #[serde(flatten)]
    link: Link,
    text_revision: String,
    accepted_at: u64,
    revoked_at: Option<u64>,
    scopes: Scopes,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy_at_acceptance: Option<Policy>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Scopes {
    remote_coordinator: bool,
    automatic_setup: bool,
    #[serde(default)]
    storage_delivery: bool,
    #[serde(default = "compute_scope_default")]
    compute: bool,
    #[serde(default)]
    evaluation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_training: Option<TrainingConsent>,
}

/// A separate opt-in for the isolated, device-bound Desktop lab. Neither
/// legacy compute nor evaluation consent implies authorization for training.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TrainingConsent {
    device: DeviceId,
    reviewed_profile_sha256: Sha256Digest,
    tokenizer_contract_sha256: Sha256Digest,
    record_sha256: Sha256Digest,
}

impl DesktopCompute {
    pub(super) fn training_lab(&self) -> bool {
        cfg!(debug_assertions)
            && self.transfer_identity.as_ref().is_some_and(|id| {
                id.evaluation_preview
                    && std::env::var("KVALAH_LAB_TRAINING_DEVICE").as_deref()
                        == Ok(id.device.as_str())
            })
    }

    fn training_config(
        &self,
        app: &App,
        prefs: &Preferences,
        approval: &TrainingConsent,
    ) -> ApiResult<WorkerConfig> {
        if !self.training_lab()
            || !prefs.enabled
            || !prefs.fusion
            || app.registered_workspace
            || self.transfer_identity.as_ref().map(|i| &i.device) != Some(&approval.device)
            || prefs.participation.link.as_ref().map(|l| &l.device_id) != Some(&approval.device)
        {
            return Err(blocked());
        }
        let (runtime, model, _) = super::preparation::evaluation_setup(app, &prefs.setup)?;
        let rec = super::mlx_preflight::record(app, &prefs.setup)?
            .pop()
            .ok_or_else(|| {
                domain(
                    ErrorCode::PreflightFailed,
                    "Run local training preflight first",
                )
            })?;
        if super::datasets::digest_json(&rec)? != approval.record_sha256
            || rec["profile_sha256"] != json!(approval.reviewed_profile_sha256)
            || rec["admission"]["policy_revision"] != json!(prefs.policy.revision)
            || rec["admission"]["gpu_target_pct"] != json!(prefs.policy.gpu_target_pct)
            || rec["recorded_at"]
                .as_u64()
                .and_then(|ts| clock().checked_sub(ts))
                .is_none_or(|age| age >= 86_400_000)
        {
            return Err(domain(
                ErrorCode::PreflightFailed,
                "Review the current profile, policy and measurements",
            ));
        }
        let mut config = Self::worker_config(
            app,
            prefs,
            (
                runtime.python.clone(),
                super::preparation::python_root(app)?,
            ),
            false,
            kvalah_core::MAX_SAFE_INTEGER,
        )?;
        let approved: kvalah_worker::FusionModel = decode(json!({
             "directory":model.directory,"files_digest":model.files_digest,
             "max_context":rec["profile"]["context"],"native":{
               "profile_id":prefs.setup.profile_id,"backend":model.backend,"tokenizer_contract_sha256":approval.tokenizer_contract_sha256,
               "reviewed_profile_sha256":approval.reviewed_profile_sha256,"preflight":rec
             }
        }))?;
        approved.verify_native_profile().map_err(worker_error)?;
        config.fusion_model = Some(approved);
        config.capacity.gpu_slots = 1;
        // The capacity represents the queue's accounting range. Fresh local
        // samples and the Coordinator separately enforce memory admission.
        config.capacity.vram_bytes = if model.backend == kvalah_protocol::dto::Backend::Cuda {
            kvalah_core::MAX_SAFE_INTEGER
        } else {
            0
        };
        config.fusion_opt_in = true;
        Ok(config)
    }
}

fn compute_scope_default() -> bool {
    true
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Participation {
    pub link: Option<Link>,
    pub enabled: bool,
    pub paused: bool,
    consents: Vec<Consent>,
}

impl Participation {
    fn current(&self) -> Option<&Consent> {
        self.consents.iter().rev().find(|consent| {
            self.link.as_ref() == Some(&consent.link)
                && consent.revoked_at.is_none()
                && consent.text_revision == TERMS
        })
    }

    pub fn has_consent(&self) -> bool {
        self.current().is_some()
    }

    pub fn automatic(&self) -> bool {
        self.current().is_some_and(|c| c.scopes.automatic_setup)
    }

    pub fn storage_allowed(&self) -> bool {
        self.current()
            .is_some_and(|consent| consent.scopes.storage_delivery)
    }

    pub fn compute_allowed(&self) -> bool {
        self.current().is_some_and(|consent| consent.scopes.compute)
    }

    pub fn evaluation_allowed(&self) -> bool {
        self.current()
            .is_some_and(|consent| consent.scopes.evaluation)
    }

    fn training(&self) -> Option<&TrainingConsent> {
        self.current()?.scopes.native_training.as_ref()
    }
    pub(super) fn training_allowed(&self) -> bool {
        self.training().is_some()
    }

    pub fn consent_view(&self) -> Value {
        let link = self.link.as_ref();
        json!({"required":link.is_some() && !self.has_consent(),"current":self.current(),"history":self.consents,
        "text":{"text_revision":TERMS,"project_id":link.map(|l| &l.project_id),"endpoint":link.map(|l| &l.endpoint),
            "fingerprint":link.map(|l| &l.fingerprint),"remote":false,"facts":{
                "downloads":"The Coordinator supplies task rows and adapters. Setup downloads require separate size approval.",
                "storage_delivery":"Opt in to signed Storage assignments using the current network and resource limits.",
                "evaluation":"Opt in to signed Evaluation jobs, which load your verified local model and return a signed measurement.",
                "uploads":"Only assigned adapter updates, task metrics, and runtime capabilities are sent.",
                "resources":"Compute follows your local resource limits and current Governor decision.",
                "control":"You can pause work, stop participation, or revoke consent at any time."
            }}})
    }

    pub fn link_view(&self, worker: Option<&LocalWorker>) -> Value {
        let Some(link) = &self.link else {
            return Value::Null;
        };
        let observed = worker
            .filter(|w| Link::scoped(w.runtime.enrollment(), link.worker_scope) == *link)
            .map(|w| w.runtime.snapshot());
        let state = observed
            .as_ref()
            .and_then(|s| serde_json::to_value(s.registration).ok())
            .filter(|s| !s.is_null())
            .unwrap_or_else(|| json!("pending"));
        json!({"endpoint":link.endpoint,"project_id":link.project_id,"fingerprint":link.fingerprint,
            "device_id":link.device_id,"device_state":state,"connected":observed.is_some_and(|s| s.connected)})
    }

    fn accept(&mut self, input: Value, policy: &Policy) -> ApiResult<bool> {
        let link = self
            .link
            .clone()
            .ok_or_else(|| domain(ErrorCode::SetupRequired, "Pair the Worker first"))?;
        if input["text_revision"] != TERMS || input["project_id"] != link.project_id {
            return Err(domain(
                ErrorCode::Conflict,
                "Project or terms changed. Read the current consent.",
            ));
        }
        let automatic = input["prepare"] == true;
        let compute = match input.get("compute") {
            Some(value) => value.as_bool().ok_or_else(invalid)?,
            None => true,
        };
        if automatic && !compute {
            return Err(invalid());
        }
        let storage_delivery = match input.get("storage_delivery") {
            Some(value) => value.as_bool().ok_or_else(invalid)?,
            None => self.storage_allowed(),
        };
        let evaluation = match input.get("evaluation") {
            Some(value) => value.as_bool().ok_or_else(invalid)?,
            None => self.evaluation_allowed(),
        };
        let native_training: Option<TrainingConsent> = input
            .get("native_training")
            .cloned()
            .map(decode)
            .transpose()?;
        if let Some(approval) = &native_training
            && (compute
                || automatic
                || evaluation
                || storage_delivery
                || approval.device != link.device_id)
        {
            return Err(invalid());
        }
        if self.current().is_none_or(|c| {
            c.scopes.native_training != native_training
                || c.scopes.automatic_setup != automatic
                || c.scopes.storage_delivery != storage_delivery
                || c.scopes.compute != compute
                || c.scopes.evaluation != evaluation
        }) {
            let now = clock();
            for consent in self
                .consents
                .iter_mut()
                .filter(|c| c.link == link && c.revoked_at.is_none())
            {
                consent.revoked_at = Some(now);
            }
            if self.consents.len() == 128 {
                return Err(domain(ErrorCode::TooLarge, "Consent history is full"));
            }
            self.consents.push(Consent {
                link,
                text_revision: TERMS.into(),
                accepted_at: now,
                revoked_at: None,
                scopes: Scopes {
                    remote_coordinator: false,
                    automatic_setup: automatic,
                    storage_delivery,
                    compute,
                    evaluation,
                    native_training,
                },
                policy_at_acceptance: automatic.then(|| policy.clone()),
            });
        }
        self.enabled = !automatic;
        Ok(automatic)
    }

    fn revoke(&mut self) {
        let now = clock();
        for consent in &mut self.consents {
            if consent.revoked_at.is_none() {
                consent.revoked_at = Some(now);
            }
        }
        self.enabled = false;
    }
}

impl ExecutionPermit for crate::ownership::Lease {
    fn quiesced(self: Box<Self>) -> io::Result<()> {
        (*self).quiesced()
    }
}

pub(super) fn domain(code: ErrorCode, detail: &'static str) -> ApiError {
    bridge_error(KvalahError::new(code, detail))
}

fn worker_error(error: kvalah_worker::WorkerError) -> ApiError {
    bridge_error(KvalahError::new(
        error.code().parse().unwrap_or(ErrorCode::Unavailable),
        "Native Worker connection failed",
    ))
}

pub(super) fn worker_store(scope: Option<Sha256Digest>) -> String {
    scope.map_or_else(
        || WORKER_STORE.to_owned(),
        |digest| format!("{WORKER_STORE}-{digest}"),
    )
}

fn worker_profile(app: &App, scope: Option<Sha256Digest>) -> kvalah_core::Result<Profile> {
    let name = worker_store(scope);
    let target = app.profile.join(&name);
    if target
        .try_exists()
        .map_err(|_| KvalahError::new(ErrorCode::Unavailable, "cannot inspect Worker profile"))?
    {
        app.data.child(&name, false)?;
        Profile::open(&target)
    } else {
        Profile::create(&target, Backend::Rust)
    }
}

fn enrollment(app: &App, scope: Option<Sha256Digest>) -> ApiResult<Option<Enrollment>> {
    let name = worker_store(scope);
    if !app
        .profile
        .join(&name)
        .try_exists()
        .map_err(|_| unavailable())?
    {
        return Ok(None);
    }
    app.data
        .child(&name, false)
        .map_err(bridge_error)?
        .read("worker-enrollment.json", 4096)
        .map_err(bridge_error)?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|_| invalid()))
        .transpose()
}

pub(super) fn disk_available(app: &App) -> Option<u64> {
    let handle = app.data.lock_file(".volume-probe").ok()?;
    u64::try_from(kvalah_platform::volume_space(&handle).ok()?.available).ok()
}

fn invitation_target(invitation: &str) -> ApiResult<(String, String)> {
    // Worker validates the full invitation and the pin before sending its public enrollment.
    let uri = url::Url::parse(invitation.trim()).map_err(|_| invalid())?;
    if uri.scheme() != "kvalah-compute" || uri.host_str() != Some("pair") {
        return Err(invalid());
    }
    let fields = uri
        .query_pairs()
        .collect::<std::collections::BTreeMap<_, _>>();
    let endpoint = fields.get("e").ok_or_else(invalid)?;
    let pin = fields.get("fp").ok_or_else(invalid)?;
    let target = url::Url::parse(endpoint).map_err(|_| invalid())?;
    if !matches!(target.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback() || ip.is_private())
        || target.scheme() != "https"
        || !matches!(target.path(), "/" | "")
        || !target.username().is_empty()
        || target.password().is_some()
        || target.query().is_some()
        || target.fragment().is_some()
    {
        return Err(domain(
            ErrorCode::ForbiddenScope,
            "Use a pinned Coordinator on loopback or a private LAN address",
        ));
    }
    Ok((
        target.origin().ascii_serialization(),
        pin.replace(':', "").to_lowercase(),
    ))
}

impl DesktopCompute {
    fn participation_requested(&self, preferences: &Preferences) -> bool {
        let participation = &preferences.participation;
        preferences.enabled
            && participation.link.is_some()
            && participation.enabled
            && !participation.paused
            && ((preferences.setup.mock_ready() && participation.compute_allowed())
                || (self.training_lab() && preferences.fusion && participation.training_allowed())
                || participation.storage_allowed()
                || self.evaluation_preview() && participation.evaluation_allowed())
    }

    fn worker_settings(
        &self,
        app: &App,
        preferences: &Preferences,
        pairing: bool,
    ) -> ApiResult<(DeviceId, Keys, WorkerConfig, bool, SensorSource)> {
        let storage_opt_in = !pairing && preferences.participation.storage_allowed();
        if let Some(identity) = &self.transfer_identity {
            if !pairing && let Some(approval) = preferences.participation.training() {
                let config = self.training_config(app, preferences, approval)?;
                return Ok((
                    identity.device.clone(),
                    identity.keys.clone(),
                    config,
                    false,
                    SensorSource::Platform,
                ));
            }
            let evaluation_scope = !pairing
                && identity.evaluation_preview
                && preferences.participation.evaluation_allowed();
            let evaluation = evaluation_scope
                .then(|| {
                    let root = super::preparation::python_root(app)?;
                    let (runtime, model, _) =
                        super::preparation::evaluation_setup(app, &preferences.setup)?;
                    Ok::<_, ApiError>((runtime.python.clone(), root, model))
                })
                .transpose();
            let selected = match evaluation {
                Ok(selected) => selected,
                Err(error) => {
                    eprintln!(
                        "Native Evaluation setup: {}",
                        error.code.unwrap_or("SETUP_REQUIRED")
                    );
                    None
                }
            };
            let (python, root, model) = match selected {
                Some((python, root, model)) => (python, root, Some(model)),
                None => (PathBuf::new(), PathBuf::new(), None),
            };
            let mut config = Self::worker_config(
                app,
                preferences,
                (python, root),
                storage_opt_in,
                if model.is_some() {
                    kvalah_core::MAX_SAFE_INTEGER
                } else {
                    32 << 20
                },
            )?;
            config.evaluation_delivery_opt_in = evaluation_scope;
            if let Some(model) = model {
                config.capacity.gpu_slots = 1;
                config.capacity.vram_bytes = kvalah_core::MAX_SAFE_INTEGER;
                config.evaluation_model = Some(model);
            }
            return Ok((
                identity.device.clone(),
                identity.keys.clone(),
                config,
                false,
                SensorSource::Platform,
            ));
        }
        let fixture = self.fixture(app)?.worker.ok_or_else(unavailable)?;
        let compute_preflight = !pairing
            && preferences.setup.mock_ready()
            && preferences.participation.compute_allowed();
        let (python, python_root) = if compute_preflight || !storage_opt_in {
            let python = preferences
                .setup
                .runtime
                .as_ref()
                .map(|runtime| runtime.python.clone())
                .unwrap_or_else(|| fixture.python.clone());
            match kvalah_platform::interpreter(&python) {
                Ok(_) => (python, super::preparation::python_root(app)?),
                Err(_) if storage_opt_in || !compute_preflight => (PathBuf::new(), PathBuf::new()),
                Err(_) => {
                    return Err(domain(
                        ErrorCode::RuntimeRequired,
                        "Choose an existing Python runtime",
                    ));
                }
            }
        } else {
            (PathBuf::new(), PathBuf::new())
        };
        let compute_configured = compute_preflight && !python.as_os_str().is_empty();
        let keys: Keys = Arc::new(
            SyntheticSecretStore::from_pkcs8_b64(fixture.device.clone(), &fixture.signer)
                .map_err(bridge_error)?,
        );
        let ram = fixture
            .sensors
            .as_ref()
            .and_then(|sample| sample.ram_available_bytes)
            .unwrap_or_default();
        let config =
            Self::worker_config(app, preferences, (python, python_root), storage_opt_in, ram)?;
        Ok((
            fixture.device,
            keys,
            config,
            compute_configured,
            SensorSource::Fixture(fixture.sensors),
        ))
    }

    fn worker_config(
        app: &App,
        preferences: &Preferences,
        (python, python_root): (PathBuf, PathBuf),
        storage_opt_in: bool,
        ram_bytes: u64,
    ) -> ApiResult<WorkerConfig> {
        let unix_guard = if cfg!(unix) && !python.as_os_str().is_empty() {
            Some(std::env::current_exe().map_err(|_| unavailable())?)
        } else {
            None
        };
        Ok(WorkerConfig {
            python,
            python_root,
            app_version: app.version.clone(),
            policy: preferences.policy.clone(),
            capacity: Resources {
                cpu_millicores: 1000,
                ram_bytes,
                traffic_bytes: 1 << 30,
                transfers: 1,
                ..Default::default()
            },
            disk_available_bytes: disk_available(app).unwrap_or_default(),
            fusion_opt_in: false,
            fusion_model: None,
            evaluation_model: None,
            evaluation_delivery_opt_in: false,
            storage_opt_in,
            data_path_bps: None,
            transfer_mode: TransferMode::Auto,
            unix_guard,
        })
    }

    /// Reopen the selected profile. Merely connecting never enables assignments.
    pub(super) async fn connect_worker(&self, app: &App, state: &mut Inner) -> ApiResult<()> {
        if state.worker.as_ref().is_some_and(|w| !w.task.is_finished()) {
            return Ok(());
        }
        if state
            .worker_stop
            .as_ref()
            .is_some_and(|stop| *stop.borrow() != Some(true))
        {
            return Err(domain(
                ErrorCode::Unavailable,
                "Previous Worker is still shutting down",
            ));
        }
        state.stop_worker().await.map_err(|_| unavailable())?;
        let (device, keys, config, compute_configured, sensors) =
            self.worker_settings(app, &state.preferences, false)?;
        let expected = state
            .preferences
            .participation
            .link
            .as_ref()
            .ok_or_else(invalid)?;
        let scope = expected.worker_scope;
        if !enrollment(app, scope)?.is_some_and(|link| {
            link.device == device
                && link.key_digest == keys.identity().digest()
                && *expected == Link::scoped(&link, scope)
        }) {
            return Err(domain(
                ErrorCode::Conflict,
                "The saved Worker link does not match its enrollment and identity",
            ));
        }
        let runtime = Worker::reopen(
            worker_profile(app, scope).map_err(bridge_error)?,
            config,
            keys,
        )
        .await
        .map_err(worker_error)?;
        state.worker = Some(Self::start_worker(
            app,
            &state.preferences,
            runtime,
            sensors,
            compute_configured,
        )?);
        Ok(())
    }

    fn start_worker(
        app: &App,
        preferences: &Preferences,
        runtime: Arc<Worker>,
        sensors: SensorSource,
        compute_configured: bool,
    ) -> ApiResult<LocalWorker> {
        let source = format!(
            "worker-{}",
            STANDARD.encode(Sha256::digest(
                json!(runtime.device()).to_string().as_bytes()
            ))
        );
        runtime
            .bind_device_budget(Arc::new(crate::ownership::budget::Account(
                app.profile.clone(),
                source.clone(),
            )))
            .map_err(worker_error)?;
        let ownership =
            crate::ownership::WorkerOwnership::with_source(app.profile.clone(), Some(source));
        runtime
            .fence_execution(Arc::new(move |workload| {
                Ok(Box::new(ownership.take(workload)?))
            }))
            .map_err(worker_error)?;
        if runtime.native_evaluation_configured() {
            let (_, model, fingerprint) =
                super::preparation::evaluation_setup(app, &preferences.setup)?;
            runtime
                .bind_local_preflight(fingerprint, model.max_context)
                .map_err(worker_error)?;
        } else if compute_configured {
            let preflight = &preferences.setup.preflight;
            runtime
                .bind_local_preflight(
                    digest(preflight, "fingerprint")?,
                    decode(preflight["max_length"].clone())?,
                )
                .map_err(worker_error)?;
        }
        runtime.enable_locally(false);
        let task = tokio::spawn({
            let runtime = runtime.clone();
            async move {
                let sample = async {
                    loop {
                        if let Some(sample) = sensors.sample() {
                            runtime.set_sensors(sample);
                        }
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                };
                tokio::select! { result=runtime.run()=>result, ()=sample=>Ok(()) }
            }
        });
        Ok(LocalWorker { runtime, task })
    }

    pub(super) async fn reconcile_participation(
        &self,
        app: &App,
        state: &mut Inner,
    ) -> ApiResult<()> {
        let run = self.participation_requested(&state.preferences);
        if run && state.worker.as_ref().is_none_or(|w| w.task.is_finished()) {
            self.connect_worker(app, state).await?;
        }
        if let Some(worker) = &state.worker {
            worker
                .runtime
                .pause_locally(state.preferences.participation.paused);
            worker.runtime.enable_locally(run);
            worker.runtime.refresh_connection();
        }
        Ok(())
    }

    /// Reconcile the latest durable preferences after a Worker has quiesced.
    /// A slow stop does not hold the lock used by pause, revoke and state.
    pub(super) async fn reconcile_storage(
        &self,
        app: &App,
    ) -> ApiResult<tokio::sync::MutexGuard<'_, Inner>> {
        loop {
            let mut state = self.inner.lock().await;
            if self.participation_requested(&state.preferences)
                && let Some(pending) = state.worker_stop.as_ref()
                && *pending.borrow() != Some(true)
            {
                let pending = pending.clone();
                drop(state);
                Inner::wait_worker(Some(pending))
                    .await
                    .map_err(|_| unavailable())?;
                continue;
            }
            self.reconcile_participation(app, &mut state).await?;
            return Ok(state);
        }
    }

    pub(in crate::http) async fn restore_storage(&self, app: &App) {
        let mut state = self.inner.lock().await;
        if (self.training_lab() && state.preferences.participation.training_allowed()
            || state.preferences.participation.storage_allowed()
            || self.evaluation_preview() && state.preferences.participation.evaluation_allowed())
            && let Err(error) = self.reconcile_participation(app, &mut state).await
        {
            eprintln!(
                "Native Worker restore: {}",
                error.code.unwrap_or("UNAVAILABLE")
            );
        }
    }

    pub(super) async fn pair_worker(
        &self,
        app: &App,
        route: &str,
        input: Value,
    ) -> ApiResult<Value> {
        let invite = input[if route == "onboarding/join" {
            "invitation"
        } else {
            "pairing"
        }]
        .as_str()
        .filter(|s| s.len() <= 4096)
        .ok_or_else(invalid)?;
        let target = invitation_target(invite)?;
        let alias = input["alias"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("Native Desktop Worker");
        let replace = input["replace"] == true;
        let (generation, stop, current, known, device, keys, config) = {
            let mut state = self.inner.lock().await;
            if !state.preferences.enabled {
                return Err(disabled());
            }
            if state
                .pairing
                .as_ref()
                .is_some_and(|stop| !stop.is_cancelled())
            {
                return Err(domain(
                    ErrorCode::Conflict,
                    "Worker pairing is already in progress",
                ));
            }
            let current = state.preferences.participation.link.clone();
            if let Some(link) = &current
                && !replace
                && (link.endpoint != target.0
                    || !link
                        .fingerprint
                        .replace(':', "")
                        .eq_ignore_ascii_case(&target.1))
            {
                return Err(domain(
                    ErrorCode::InviteReplace,
                    "Confirm switching to another Coordinator",
                ));
            }
            let known = enrollment(app, current.as_ref().and_then(|link| link.worker_scope))?;
            if current.is_some() && known.is_none() {
                return Err(domain(
                    ErrorCode::Conflict,
                    "The current Worker enrollment could not be verified",
                ));
            }
            let (device, keys, config, _, _) =
                self.worker_settings(app, &state.preferences, true)?;
            state.invalidate_pairing();
            let stop = CancellationToken::new();
            state.pairing = Some(stop.clone());
            (
                state.pairing_generation,
                stop,
                current,
                known,
                device,
                keys,
                config,
            )
        };
        let _cancel_on_drop = stop.clone().drop_guard();
        let mut scope = None;
        let result = Worker::pair_scoped(config, device, keys, invite, alias, &stop, |proposed| {
            if known.as_ref() == Some(proposed) {
                scope = current.as_ref().and_then(|link| link.worker_scope);
                if current.is_some() {
                    return Ok(None);
                }
                return worker_profile(app, scope).map(Some);
            }
            if known.as_ref().is_some_and(|prior| {
                prior.project == proposed.project
                    && prior.coordinator_key == proposed.coordinator_key
            }) {
                return Err(KvalahError::new(
                    ErrorCode::Conflict,
                    "Use authenticated rebind to change the endpoint of a known authority",
                ));
            }
            if current.is_some() && !replace {
                return Err(KvalahError::new(
                    ErrorCode::InviteReplace,
                    "Confirm switching to another Coordinator authority",
                ));
            }
            let identity = serde_json::to_vec(proposed).map_err(|_| {
                KvalahError::new(ErrorCode::Internal, "could not encode Worker authority")
            })?;
            scope = Some(kvalah_protocol::hash::sha256(&identity));
            worker_profile(app, scope).map(Some)
        })
        .await;
        let mut state = self.inner.lock().await;
        if state.pairing_generation != generation
            || stop.is_cancelled()
            || !state.preferences.enabled
        {
            return Err(domain(ErrorCode::Stopped, "Worker pairing was cancelled"));
        }
        state.pairing = None;
        let Some(runtime) = result.map_err(worker_error)? else {
            if self.transfer_identity.is_some() {
                drop(state);
                let state = self.reconcile_storage(app).await?;
                return self.snapshot(app, &state).await;
            }
            self.connect_worker(app, &mut state).await?;
            return self.snapshot(app, &state).await;
        };
        let link = Link::scoped(runtime.enrollment(), scope);
        if state.preferences.participation.link.as_ref() == Some(&link) {
            if self.transfer_identity.is_some() {
                drop(runtime);
                drop(state);
                let state = self.reconcile_storage(app).await?;
                return self.snapshot(app, &state).await;
            }
            if state.worker.is_none() {
                self.connect_worker(app, &mut state).await?;
            }
            return self.snapshot(app, &state).await;
        }
        let mut prefs = state.preferences.clone();
        prefs.participation.link = Some(link.clone());
        prefs.participation.enabled = false;
        prefs.setup.clear_request();
        // The active pointer lives in a single durable preferences revision.
        // The destination profile is complete before this publication.
        Self::save(app, &prefs)?;
        state.cancel_setup();
        state.cancel_mlx_probe();
        let stopping = state.begin_worker_stop();
        state.preferences = prefs;
        // The pairing instance has no work permissions. Rebuild from the
        // selected profile so a previously accepted scope is advertised.
        drop(runtime);
        drop(state);
        Inner::wait_worker(stopping)
            .await
            .map_err(|_| unavailable())?;
        if self.transfer_identity.is_some() {
            let state = self.reconcile_storage(app).await?;
            return self.snapshot(app, &state).await;
        }
        let mut state = self.inner.lock().await;
        if state.preferences.enabled && state.preferences.participation.link.as_ref() == Some(&link)
        {
            self.connect_worker(app, &mut state).await?;
            self.reconcile_participation(app, &mut state).await?;
        }
        self.snapshot(app, &state).await
    }

    pub(super) async fn refresh_worker(&self, app: &App, input: &Value) -> ApiResult<Value> {
        {
            let state = self.inner.lock().await;
            verify_action_binding(app, &state, input)?;
        }
        let runtime = {
            let mut state = if self.transfer_identity.is_some() {
                self.reconcile_storage(app).await?
            } else {
                self.inner.lock().await
            };
            if let Some(expected) = input.get("expected_control") {
                let actual = action_binding(app, &state)?;
                if expected["epoch"] != actual["epoch"]
                    || expected["revision"] != actual["revision"]
                {
                    return Err(ApiError::blocked("PROFILE_CONTROL_CHANGED"));
                }
            }
            if !state.preferences.enabled {
                return Err(disabled());
            }
            if state.preferences.participation.link.is_none()
                || (self.transfer_identity.is_some() && state.worker.is_none())
            {
                return self.snapshot(app, &state).await;
            }
            self.connect_worker(app, &mut state).await?;
            state
                .worker
                .as_ref()
                .ok_or_else(unavailable)?
                .runtime
                .clone()
        };
        let prior = runtime.snapshot().last_heartbeat_at_ms;
        runtime.refresh_connection();
        tokio::time::timeout(Duration::from_secs(5), async {
            while runtime.snapshot().last_heartbeat_at_ms == prior
                && runtime.snapshot().last_error.is_none()
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| unavailable())?;
        let state = self.inner.lock().await;
        self.snapshot(app, &state).await
    }

    pub(super) async fn participation_action(
        &self,
        app: &App,
        state: &mut Inner,
        route: &str,
        input: Value,
    ) -> ApiResult<bool> {
        let mut prefs = state.preferences.clone();
        let mut prepare = false;
        let mut replace_worker = false;
        match route {
            "link/forget" => {
                state.cancel_setup();
                replace_worker = true;
                prefs.participation.link = None;
                prefs.participation.enabled = false;
                prefs.setup.clear_request();
                // Retain the inactive pinned enrollment so a crash cannot erase the identity.
                // Re-pairing requires an explicit invitation; the old link alone cannot enable work.
            }
            "consent/accept" => {
                if self.transfer_identity.is_some()
                    && (input["compute"] != false
                        || input["prepare"] == true
                        || !self.evaluation_preview() && input["evaluation"] == true)
                {
                    return Err(blocked());
                }
                if let Some(value) = input.get("native_training") {
                    if !self.training_lab()
                        || input["reviewed_training"] != true
                        || input["storage_delivery"] != false
                        || input["evaluation"] != false
                        || state.mlx_probe.is_some()
                    {
                        return Err(blocked());
                    }
                    self.training_config(app, &prefs, &decode(value.clone())?)?;
                }
                prepare = prefs.participation.accept(input, &prefs.policy)?;
                let previous = &state.preferences.participation;
                if self.evaluation_preview() {
                    prefs.participation.enabled = previous.enabled;
                }
                let next = &prefs.participation;
                if self.transfer_identity.is_some() {
                    replace_worker = next.training() != previous.training()
                        || next.storage_allowed() && !previous.storage_allowed()
                        || next.evaluation_allowed() && !previous.evaluation_allowed();
                } else {
                    replace_worker = next.storage_allowed() != previous.storage_allowed()
                        || next.compute_allowed() != previous.compute_allowed();
                }
                if prepare {
                    prefs.setup.requested = true;
                }
            }
            "consent/revoke" => {
                state.cancel_setup();
                if let Some(worker) = &state.worker {
                    worker.runtime.enable_locally(false);
                    worker.runtime.revoke_storage();
                    worker.runtime.revoke_evaluation();
                }
                prefs.participation.revoke();
                prefs.setup.clear_request();
                replace_worker = self.transfer_identity.is_some();
            }
            "participation" => {
                let enabled = input["enabled"].as_bool().ok_or_else(invalid)?;
                if enabled && prefs.participation.link.is_none() {
                    return Err(domain(ErrorCode::SetupRequired, "Pair the Worker first"));
                }
                if enabled && !prefs.participation.has_consent() {
                    return Err(domain(
                        ErrorCode::ConsentRequired,
                        "Read and accept the current project consent",
                    ));
                }
                if !enabled {
                    replace_worker = self.transfer_identity.is_some();
                    state.cancel_setup();
                    prefs.setup.clear_request();
                    if let Some(worker) = &state.worker {
                        worker.runtime.enable_locally(false);
                    }
                }
                prefs.participation.enabled = enabled;
            }
            "pause" | "resume" => {
                prefs.participation.paused = route == "pause";
                if prefs.participation.paused {
                    replace_worker = self.transfer_identity.is_some();
                    state.cancel_setup();
                    prefs.setup.clear_request();
                    if let Some(worker) = &state.worker {
                        worker.runtime.pause_locally(true);
                    }
                }
            }
            _ => return Err(invalid()),
        }
        if replace_worker && self.transfer_identity.is_none() {
            state.stop_worker().await.map_err(|_| unavailable())?;
        }
        if state.preferences.participation.training().is_some()
            && prefs.participation.training() != state.preferences.participation.training()
            && let Some(worker) = &state.worker
        {
            worker.runtime.enable_locally(false);
            worker
                .runtime
                .set_fusion_consent(false)
                .map_err(worker_error)?;
        }
        Self::save(app, &prefs)?;
        if self.transfer_identity.is_some()
            && let Some(worker) = &state.worker
        {
            if !prefs.participation.storage_allowed() {
                worker.runtime.revoke_storage();
            }
            if self.evaluation_preview() && !prefs.participation.evaluation_allowed() {
                worker.runtime.revoke_evaluation();
            }
        }
        state.preferences = prefs;
        if self.transfer_identity.is_some() {
            if replace_worker {
                state.begin_worker_stop();
            }
        } else {
            self.reconcile_participation(app, state).await?;
        }
        Ok(prepare)
    }
}

#[cfg(test)]
mod lab_grant_tests {
    use super::*;
    #[test]
    fn consent_is_separate_link_bound_and_revocable() {
        let device = "dev-12345678901234567890123456789012";
        let link = Link {
            endpoint: "https://127.0.0.1:1210".into(),
            project_id: "qa-only".into(),
            fingerprint: "1".repeat(64),
            device_id: serde_json::from_value(json!(device)).unwrap(),
            worker_scope: None,
        };
        let mut part = Participation {
            link: Some(link.clone()),
            ..Default::default()
        };
        let policy = Policy::default();
        let mut req = json!({"text_revision":TERMS,"project_id":"qa-only","compute":false,"prepare":false,
            "storage_delivery":false,"evaluation":true});
        assert!(part.accept(req.clone(), &policy).is_ok());
        assert!(!part.training_allowed());
        req["native_training"] = json!({"device":device,"reviewed_profile_sha256":"1".repeat(64),
           "record_sha256":"2".repeat(64),"tokenizer_contract_sha256":"3".repeat(64)});
        assert!(part.accept(req.clone(), &policy).is_err());
        req["evaluation"] = json!(false);
        let mut other = req.clone();
        other["native_training"]["device"] = json!("dev-22345678901234567890123456789012");
        assert!(part.accept(other, &policy).is_err());
        assert!(part.accept(req.clone(), &policy).is_ok());
        assert!(part.training_allowed());
        let encoded = serde_json::to_vec(&part).unwrap();
        let mut restored: Participation = serde_json::from_slice(&encoded).unwrap();
        restored.link.as_mut().unwrap().fingerprint = "2".repeat(64);
        assert!(!restored.training_allowed());
        restored.link = Some(link);
        restored.revoke();
        assert!(!restored.training_allowed());
        req.as_object_mut().unwrap().remove("native_training");
        assert!(restored.accept(req, &policy).is_ok());
        assert!(!restored.training_allowed());
    }
}
