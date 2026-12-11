use super::{App, Devices, Lease, Workload, gguf_library::Model, settings};
use kvalah_core::Sha256Digest;
use kvalah_inference::{
    assets::{self, AssetPlan},
    engine::{EngineLiveness, EngineTuning, ManagedEngine},
    gguf,
    peer::TunnelClient,
    pool::PoolPlan,
};
use kvalah_storage::Directory;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs, io,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use assets::BUILD;
const CPU_DIRECTORY_ENV: &str = "KVALAH_RUST07_CPU_ENGINE_DIR";
const MODEL_DIRECTORY_ENV: &str = "KVALAH_RUST07_CPU_MODEL_DIR";

#[derive(Clone)]
struct Installation {
    directory: PathBuf,
    llama: Option<PathBuf>,
    rpc: Option<PathBuf>,
    build: Option<&'static str>,
    cpu_fixture: bool,
}

fn binary(directory: &Path, names: &[&str], depth: u8, visits: &mut u16) -> Option<PathBuf> {
    if *visits >= 512 {
        return None;
    }
    *visits += 1;
    let mut entries: Vec<_> = fs::read_dir(directory)
        .ok()?
        .filter_map(Result::ok)
        .take(513)
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    for name in names {
        let name = format!("{name}{suffix}");
        for entry in &entries {
            if entry.file_name() == name.as_str()
                && entry.file_type().is_ok_and(|kind| kind.is_file())
            {
                return Some(entry.path());
            }
        }
    }
    if depth == 0 {
        return None;
    }
    entries
        .iter()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .find_map(|entry| binary(&entry.path(), names, depth - 1, visits))
}

fn locate(
    directory: &Path,
    build: Option<&'static str>,
    cpu_fixture: bool,
) -> Option<Installation> {
    let directory = directory.canonicalize().ok()?;
    let llama = binary(&directory, &["llama-server"], 3, &mut 0);
    let rpc = binary(&directory, &["ggml-rpc-server", "rpc-server"], 3, &mut 0);
    if llama.is_none() && rpc.is_none() {
        return None;
    }
    Some(Installation {
        directory,
        llama,
        rpc,
        build,
        cpu_fixture,
    })
}

fn fixture_dir(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os(name).map(PathBuf::from)?;
    if !path.is_absolute() {
        return None;
    }
    path.canonicalize().ok().filter(|p| p.is_dir())
}

fn custom_directory(app: &App, path: &str) -> io::Result<PathBuf> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(io::Error::other("an absolute engine directory is required"));
    }
    let real = path.canonicalize()?;
    if !real.is_dir()
        || !(real.starts_with(&app.workspace)
            || fixture_dir(CPU_DIRECTORY_ENV).is_some_and(|dir| real == dir))
    {
        return Err(io::Error::other(
            "the configured engine directory is outside the Desktop lab",
        ));
    }
    Ok(real)
}

fn installation(app: &App, configured: &str) -> Option<Installation> {
    if !configured.is_empty() {
        let path = custom_directory(app, configured).ok()?;
        let fixture = fixture_dir(CPU_DIRECTORY_ENV).is_some_and(|dir| dir == path);
        return locate(&path, fixture.then_some(BUILD), fixture);
    }
    let local_root = app.profile.join("llama.cpp");
    if let Some(root) = local_root
        .canonicalize()
        .ok()
        .filter(|path| path.starts_with(&app.profile))
        && let Ok(entries) = fs::read_dir(root)
    {
        let mut installed: Vec<_> = entries
            .filter_map(Result::ok)
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && name.starts_with("b12651-")
                    && !name.ends_with(".part")
            })
            .take(32)
            .collect();
        installed.sort_by_key(|entry| entry.file_name());
        if let Some(found) = installed.iter().find_map(|entry| {
            locate(
                &entry.path(),
                Some(BUILD),
                entry.file_name() == "b12651-cpu",
            )
        }) {
            return Some(found);
        }
    }
    locate(&fixture_dir(CPU_DIRECTORY_ENV)?, Some(BUILD), true)
}

fn managed_installation(app: &App) -> Option<Installation> {
    let plan = AssetPlan::select("cpu")?;
    let root = app.profile.join("llama.cpp");
    let directory = plan.directory(&root);
    let inst = locate(&directory, Some(BUILD), true)?;
    if inst.directory != directory || inst.llama.is_none() {
        return None;
    }
    let metadata = Directory::open(&inst.directory)
        .ok()?
        .read("native-install.json", 8192)
        .ok()??;
    let metadata: Value = serde_json::from_slice(&metadata).ok()?;
    plan.matches_installation(&metadata).then_some(inst)
}

fn require_memory(needed: u64) -> io::Result<()> {
    let available =
        available_model_memory().ok_or_else(|| io::Error::other("GGUF_MEMORY_UNAVAILABLE"))?;
    if available < needed {
        return Err(io::Error::other(format!(
            "GGUF_MEMORY_LIMIT {available} {needed}"
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn available_model_memory() -> Option<u64> {
    let memory = kvalah_platform::windows_sensors::memory().ok()?;
    (!memory.low).then_some(memory.available_bytes)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn available_model_memory() -> Option<u64> {
    let memory = kvalah_platform::unified_memory().ok()?;
    matches!(memory.pressure, kvalah_platform::UnifiedPressure::Normal)
        .then_some(memory.available_bytes)
}

#[cfg(target_os = "linux")]
fn available_model_memory() -> Option<u64> {
    let data = fs::read_to_string("/proc/meminfo").ok()?;
    let available = data
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    available
        .split_ascii_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

#[cfg(not(any(
    windows,
    all(target_os = "macos", target_arch = "aarch64"),
    target_os = "linux"
)))]
fn available_model_memory() -> Option<u64> {
    None
}

fn model_store(app: &App) -> PathBuf {
    // Compatibility with the existing Ollama layout is exercised on a
    // lab-only copy. A model selected explicitly can be in the workspace.
    fixture_dir(MODEL_DIRECTORY_ENV).unwrap_or_else(|| app.profile.join("ollama-models"))
}

fn select_model(app: &App, input: &Value) -> io::Result<PathBuf> {
    let root = model_store(app);
    let file = input["model"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .trim_matches('"');
    if file.is_empty() {
        let model = input["ollamaModel"].as_str().unwrap_or_default();
        return gguf::resolve_ollama_model(&root, model).map(|entry| entry.path);
    }
    let path = Path::new(file);
    if !path.is_absolute() {
        return Err(io::Error::other(
            "an absolute GGUF model location is required",
        ));
    }
    let path = path.canonicalize()?;
    let in_store = root.canonicalize().is_ok_and(|root| path.starts_with(root));
    if !path.starts_with(&app.workspace) && !in_store {
        return Err(io::Error::other(
            "the selected model is outside the Desktop lab workspace and model store",
        ));
    }
    gguf::inspect_file(&path)?;
    Ok(path)
}

fn free_endpoint() -> io::Result<SocketAddr> {
    let socket = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    socket.local_addr()
}

struct Engine {
    process: ManagedEngine,
    address: SocketAddr,
    lease: Lease,
    build: Option<&'static str>,
}

impl Engine {
    async fn stop(self) -> io::Result<()> {
        self.process.shutdown().await?;
        self.lease.quiesced()
    }
}

struct PeerTunnel {
    tunnel: TunnelClient,
    id: String,
    name: String,
    link: String,
    devices: Vec<Value>,
}

struct ActivePool {
    managed: Option<Sha256Digest>,
    engine: Engine,
    tunnels: Vec<PeerTunnel>,
    key: String,
    context: u32,
    warnings: Vec<String>,
    observed_devices: Vec<kvalah_inference::engine::EngineDevice>,
}

impl ActivePool {
    fn base(&self) -> String {
        format!("http://{}/v1", self.engine.address)
    }
    async fn stop(self) -> io::Result<()> {
        let process = self.engine.stop().await;
        for tunnel in self.tunnels {
            let _ = tunnel.tunnel.close().await;
        }
        process
    }
}

#[derive(Default)]
struct PoolState {
    pending: Option<CancellationToken>,
    active: Option<ActivePool>,
    error: String,
}

struct RunningRpc {
    address: SocketAddr,
    build: Option<&'static str>,
    live: EngineLiveness,
}

#[derive(Default)]
struct InstallState {
    running: bool,
    result: Option<String>,
}

#[derive(Default)]
pub(super) struct Runner {
    pool_stopping: tokio::sync::Mutex<()>,
    rpc: Mutex<Option<Engine>>,
    pool: Mutex<PoolState>,
    // Endpoint is stored separately so the hot generation path can check the
    // exact running pool without blocking on asynchronous device operations.
    owned_base: std::sync::Mutex<Option<(String, EngineLiveness)>>,
    peer_rpc: std::sync::Mutex<Option<RunningRpc>>,
    managed: std::sync::Mutex<Option<ManagedModel>>,
    install: Mutex<InstallState>,
}

struct ManagedModel {
    id: Sha256Digest,
    base: String,
    key: String,
    context: u32,
    live: EngineLiveness,
}

impl Runner {
    pub(super) fn managed_model(&self) -> Option<Sha256Digest> {
        self.managed
            .lock()
            .expect("managed model state")
            .as_ref()
            .filter(|entry| entry.live.active())
            .map(|entry| entry.id)
    }

    pub(super) fn managed_ready(&self, app: &App) -> bool {
        managed_installation(app).is_some()
    }

    pub(super) fn managed_provider(&self, id: &str, config: &mut Value) -> bool {
        let registered = self.managed.lock().expect("managed model state");
        let Some(entry) = registered.as_ref().filter(|entry| {
            entry.live.active() && id.parse::<Sha256Digest>().ok() == Some(entry.id)
        }) else {
            return false;
        };
        config["baseUrl"] = json!(entry.base);
        config["apiKey"] = json!(entry.key);
        config["provider"] = json!("openai");
        config["context"] = json!(entry.context);
        true
    }

    pub(super) async fn load_managed(
        &self,
        app: &App,
        model: &Model,
        file: PathBuf,
        ctx: u32,
    ) -> io::Result<()> {
        if self.managed_model() == Some(model.id) {
            return Ok(());
        }
        let cancel = app.shutdown.child_token();
        {
            let mut state = self.pool.lock().await;
            if state.active.is_some() || state.pending.is_some() || cancel.is_cancelled() {
                return Err(io::Error::other(
                    "an inference engine already owns resources",
                ));
            }
            state.pending = Some(cancel.clone());
            state.error.clear();
        }
        let result = self
            .launch_managed(app, model, file, ctx, cancel.clone())
            .await;
        self.finish_start(result, cancel).await
    }

    async fn launch_managed(
        &self,
        app: &App,
        model: &Model,
        file: PathBuf,
        ctx: u32,
        cancel: CancellationToken,
    ) -> io::Result<ActivePool> {
        let inst =
            managed_installation(app).ok_or_else(|| io::Error::other("GGUF_RUNTIME_MISSING"))?;
        let binary = inst
            .llama
            .ok_or_else(|| io::Error::other("GGUF_RUNTIME_MISSING"))?;
        let reserve = app.compute.memory_reserve().await;
        // Reserve two copies of the weights, a bounded CPU context budget and
        // allocator headroom. The same host check is repeated under ownership.
        let needed = reserve
            .saturating_add(model.bytes.saturating_mul(2))
            .saturating_add(u64::from(ctx) << 20)
            .saturating_add(512 << 20);
        require_memory(needed)?;
        let address = free_endpoint()?;
        let key = super::super::hex(&super::super::random::<24>()?);
        let plan = PoolPlan::local_cpu(file, address.port(), ctx, key.clone());
        let lease = Lease::take(&app.profile, Workload::DistributedInference)?;
        let process = (|| {
            require_memory(needed)?;
            ManagedEngine::start_pool(
                &binary,
                plan,
                EngineTuning {
                    threads: Some(std::thread::available_parallelism()?.get().min(4) as u16),
                    ..EngineTuning::default()
                },
                cancel.clone(),
            )
        })();
        let process = match process {
            Ok(process) => process,
            Err(error) => {
                lease.quiesced()?;
                return Err(error);
            }
        };
        let engine = Engine {
            process,
            address,
            lease,
            build: Some(BUILD),
        };
        let ready = match engine.process.wait_health(address.port(), &key, || 0).await {
            Ok(ready) => ready,
            Err(error) => {
                engine.stop().await?;
                return Err(error);
            }
        };
        Ok(ActivePool {
            managed: Some(model.id),
            engine,
            tunnels: Vec::new(),
            key,
            context: ready.context.unwrap_or(ctx),
            warnings: Vec::new(),
            observed_devices: Vec::new(),
        })
    }

    pub(super) async fn unload_managed(
        self: &Arc<Self>,
        app: &Arc<App>,
        id: Sha256Digest,
    ) -> io::Result<()> {
        {
            let runtime = app.runtime.lock().expect("Desktop state");
            if runtime.active.is_some() {
                return Err(io::Error::other("GGUF_MODEL_IN_USE"));
            }
            let mut managed = self.managed.lock().expect("managed model state");
            if managed.as_ref().is_none_or(|entry| entry.id != id) {
                return Ok(());
            }
            // A new turn can no longer choose this endpoint once we drop the
            // Desktop state lock. The process still holds its resource lease.
            *managed = None;
        }
        self.stop_pool(app).await
    }
    pub(super) async fn install(self: &Arc<Self>, app: Arc<App>, backend: &str) -> io::Result<()> {
        let plan = AssetPlan::select(backend)
            .ok_or_else(|| io::Error::other("no pinned runtime for the selected backend"))?;
        let root = app.profile.join("llama.cpp");
        if let Ok(meta) = root.symlink_metadata()
            && (!meta.is_dir() || meta.file_type().is_symlink())
        {
            return Err(io::Error::other("invalid llama.cpp install directory"));
        }
        fs::create_dir_all(&root)?;
        let root = root.canonicalize()?;
        if !root.starts_with(&app.profile) {
            return Err(io::Error::other(
                "llama.cpp installation must stay within the lab profile",
            ));
        }
        let mut control = self.install.lock().await;
        if control.running {
            return Err(io::Error::other(
                "llama.cpp installation is already running",
            ));
        }
        control.running = true;
        control.result = None;
        let runner = self.clone();
        let cached = std::env::var_os("KVALAH_RUST07_CPU_ENGINE_ARCHIVE")
            .map(PathBuf::from)
            .filter(|path| backend == "cpu" && path.is_absolute());
        tokio::spawn(async move {
            let existing = plan.directory(&root);
            let result = if locate(&existing, Some(BUILD), plan.backend == "cpu").is_some() {
                Ok(existing)
            } else {
                assets::install(&root, &plan, cached.as_deref(), &app.shutdown).await
            };
            let result = result.and_then(|path| {
                if locate(&path, Some(BUILD), plan.backend == "cpu").is_none() {
                    return Err(io::Error::other(
                        "pinned package contains no supported engine",
                    ));
                }
                let dev = app
                    .devices
                    .get()
                    .ok_or_else(|| io::Error::other("device settings unavailable"))?;
                dev.service
                    .replace_preference("llama", json!({"path":"","backend":plan.backend}))
            });
            let mut done = runner.install.lock().await;
            done.running = false;
            done.result = Some(
                result
                    .err()
                    .map(|error| error.to_string())
                    .unwrap_or_default(),
            );
        });
        Ok(())
    }

    pub(super) fn owns_pool(&self, endpoint: &str) -> bool {
        self.owned_base.lock().is_ok_and(|owned| {
            owned
                .as_ref()
                .is_some_and(|(base, live)| base == endpoint && live.active())
        })
    }

    pub(super) fn rpc_addr(&self) -> Option<SocketAddr> {
        self.peer_rpc
            .lock()
            .ok()?
            .as_ref()
            .filter(|rpc| rpc.live.active())
            .map(|rpc| rpc.address)
    }

    pub(super) fn rpc_build(&self) -> Option<&'static str> {
        self.peer_rpc
            .lock()
            .ok()?
            .as_ref()
            .and_then(|rpc| rpc.build)
    }

    pub(super) async fn apply_rpc(
        &self,
        app: &App,
        configured: &str,
        enabled: bool,
    ) -> io::Result<()> {
        let mut slot = self.rpc.lock().await;
        if enabled && app.shutdown.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "RPC startup cancelled",
            ));
        }
        if enabled && slot.as_ref().is_some_and(|engine| engine.process.running()) {
            return Ok(());
        }
        *self
            .peer_rpc
            .lock()
            .map_err(|_| io::Error::other("RPC state unavailable"))? = None;
        if let Some(old) = slot.take() {
            old.stop().await?;
        }
        if !enabled {
            return Ok(());
        }
        let inst = installation(app, configured)
            .ok_or_else(|| io::Error::other("llama.cpp is not available"))?;
        let path = inst
            .rpc
            .ok_or_else(|| io::Error::other("RPC engine is not available"))?;
        let address = free_endpoint()?;
        let lease = Lease::take(&app.profile, Workload::DistributedInference)?;
        let devices = if inst.cpu_fixture {
            vec!["CPU".into()]
        } else {
            Vec::new()
        };
        let process = match ManagedEngine::start_rpc(
            &path,
            address.port(),
            !inst.cpu_fixture,
            inst.cpu_fixture.then_some(1),
            &devices,
            app.shutdown.clone(),
        ) {
            Ok(process) => process,
            Err(error) => {
                lease.quiesced()?;
                return Err(error);
            }
        };
        let engine = Engine {
            process,
            address,
            lease,
            build: inst.build,
        };
        if let Err(error) = engine
            .process
            .wait_rpc(address.port(), Duration::from_secs(15))
            .await
        {
            engine.stop().await?;
            return Err(error);
        }
        *self
            .peer_rpc
            .lock()
            .map_err(|_| io::Error::other("RPC state unavailable"))? = Some(RunningRpc {
            address,
            build: inst.build,
            live: engine.process.liveness(),
        });
        *slot = Some(engine);
        Ok(())
    }

    pub(super) async fn start_pool(
        self: &Arc<Self>,
        app: Arc<App>,
        input: Value,
    ) -> io::Result<()> {
        let cancel = app.shutdown.child_token();
        {
            let mut control = self.pool.lock().await;
            if control.active.is_some() || control.pending.is_some() {
                return Err(io::Error::other("distributed pool is already active"));
            }
            control.pending = Some(cancel.clone());
            control.error.clear();
        }
        let runner = self.clone();
        tokio::spawn(async move {
            let Some(dev) = app.devices.get() else {
                return;
            };
            let result = runner.launch_pool(dev, &app, &input, cancel.clone()).await;
            let _ = runner.finish_start(result, cancel).await;
        });
        Ok(())
    }

    async fn finish_start(
        &self,
        result: io::Result<ActivePool>,
        cancel: CancellationToken,
    ) -> io::Result<()> {
        let mut control = self.pool.lock().await;
        control.pending = None;
        match result {
            Ok(pool) if !cancel.is_cancelled() => {
                *self
                    .owned_base
                    .lock()
                    .map_err(|_| io::Error::other("pool state unavailable"))? =
                    Some((pool.base(), pool.engine.process.liveness()));
                if let Some(id) = pool.managed {
                    *self.managed.lock().expect("managed model state") = Some(ManagedModel {
                        id,
                        base: pool.base(),
                        key: pool.key.clone(),
                        context: pool.context,
                        live: pool.engine.process.liveness(),
                    });
                }
                control.active = Some(pool);
                Ok(())
            }
            Ok(pool) => {
                drop(control);
                pool.stop().await?;
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "distributed pool start cancelled",
                ))
            }
            Err(error) => {
                if !cancel.is_cancelled() {
                    control.error = error.to_string();
                }
                Err(error)
            }
        }
    }

    async fn launch_pool(
        &self,
        dev: &Devices,
        app: &App,
        input: &Value,
        cancel: CancellationToken,
    ) -> io::Result<ActivePool> {
        let options = dev.service.desktop_view()?;
        let inst = installation(app, options["llama"]["path"].as_str().unwrap_or_default())
            .ok_or_else(|| io::Error::other("llama.cpp is not available"))?;
        let path = inst
            .llama
            .ok_or_else(|| io::Error::other("llama-server is not available"))?;
        let local_gpu = input["localGpu"] != false;
        let model = select_model(app, input)?;
        let context = input["ctx"].as_u64().unwrap_or(8192);
        let context: u32 = context.try_into().map_err(io::Error::other)?;
        let requested = input["workers"].as_array().map_or(&[][..], Vec::as_slice);
        if requested.len() > 32 || (requested.is_empty() && !local_gpu) {
            return Err(io::Error::other("choose one or more admitted pool devices"));
        }
        let mut ids = HashSet::new();
        let nodes = dev.service.nodes()?;
        let mut tunnels = Vec::new();
        let mut warnings = Vec::new();
        let mut disable_flash_attention = false;
        let trace = std::env::var_os("KVALAH_RUST07_RPC_TRACE").is_some();
        for id in requested {
            let Some(id) = id.as_str() else {
                return Err(io::Error::other("invalid pool device"));
            };
            if !ids.insert(id) {
                return Err(io::Error::other("a pool worker can appear only once"));
            }
            let node = nodes
                .iter()
                .find(|node| {
                    node["id"] == id
                        && node["kind"] == "kvalah"
                        && node["enabled"] != false
                        && node["memory"] == true
                })
                .ok_or_else(|| io::Error::other("pool worker is not a registered memory peer"))?;
            let started = Instant::now();
            let (peer, facts, link) = dev.probe_registered(node).await?;
            if trace {
                eprintln!(
                    "{}",
                    json!({"event":"pool_peer_proof","slot":tunnels.len(),
                    "elapsed_ms":started.elapsed().as_millis()})
                );
            }
            if facts["rpc"]["running"] != true {
                return Err(io::Error::other("paired RPC worker is unavailable"));
            }
            let build = facts["rpc"]["build"].as_str();
            if build
                .zip(inst.build)
                .is_some_and(|(remote, local)| remote != local)
            {
                return Err(io::Error::other(
                    "paired RPC engine build differs from the local engine",
                ));
            }
            if build.is_none() || inst.build.is_none() {
                warnings.push(format!("Unverified custom RPC build for {id}"));
            }
            // The pinned Apple Silicon RPC server can abort when Metal receives FLASH_ATTN_EXT.
            disable_flash_attention |=
                build == Some(BUILD) && facts["platform"] == "darwin" && facts["arch"] == "arm64";
            let tunnel = TunnelClient::bind(peer.address, peer.token, cancel.clone()).await?;
            tunnels.push(PeerTunnel {
                tunnel,
                id: id.into(),
                name: node["name"].as_str().unwrap_or(id).into(),
                link,
                devices: facts["rpc"]["devices"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            });
        }
        if cancel.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "pool start cancelled",
            ));
        }
        let address = free_endpoint()?;
        let key = super::super::hex(&super::super::random::<24>()?);
        let endpoints = tunnels
            .iter()
            .map(|t| t.tunnel.address())
            .collect::<Vec<_>>();
        let lease = if local_gpu {
            Some(Lease::take(&app.profile, Workload::DistributedInference)?)
        } else {
            None
        };
        let probe_started = Instant::now();
        let discovery = ManagedEngine::list_devices(&path, &endpoints, cancel.clone()).await;
        if trace {
            let stats = tunnels.iter().map(|t| t.tunnel.stats()).collect::<Vec<_>>();
            eprintln!(
                "{}",
                json!({"event":"pool_device_probe","elapsed_ms":probe_started.elapsed().as_millis(),
                "registered_tunnels":endpoints.len(),"devices":discovery.as_ref().ok(),
                "ok":discovery.is_ok(),"tunnels":stats})
            );
        }
        let observed_devices = discovery?;
        let remote_devices = observed_devices
            .iter()
            .filter(|entry| entry.name.starts_with("RPC"))
            .collect::<Vec<_>>();
        let reached = endpoints
            .iter()
            .filter(|endpoint| {
                remote_devices
                    .iter()
                    .any(|device| device.description == endpoint.to_string())
            })
            .count();
        // The official CPU build exposes RPC devices when loading the model,
        // even when its separate --list-devices command reports (none). Only
        // the known CPU fixture can use positive loaded placement as evidence.
        let check_loaded_placement =
            inst.cpu_fixture && !endpoints.is_empty() && remote_devices.is_empty();
        if !check_loaded_placement
            && (remote_devices.len() < endpoints.len()
                || (reached > 0 && reached < endpoints.len()))
        {
            if let Some(lease) = lease {
                lease.quiesced()?;
            }
            return Err(io::Error::other(
                "one or more registered RPC engines were unavailable during preflight",
            ));
        }
        let local_devices = observed_devices
            .iter()
            .filter(|entry| entry.is_gpu())
            .collect::<Vec<_>>();
        if local_gpu && local_devices.is_empty() {
            warnings.push("llama.cpp reported no local GPU during preflight".into());
        }
        let skip = input["skipIgpu"] != false
            && local_gpu
            && local_devices.iter().any(|device| !device.integrated());
        let keep = if skip && local_devices.iter().any(|device| device.integrated()) {
            Some(
                local_devices
                    .iter()
                    .filter(|device| !device.integrated())
                    .chain(remote_devices.iter())
                    .map(|device| device.name.clone())
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        let plan: PoolPlan =
            serde_json::from_value(json!({"model":model,"port":address.port(),"ctx":context,
            "localGpu":local_gpu,"rpc":endpoints,
            "devices":keep,"alias":"pool","apiKey":key}))?;
        // A remote-only pool still owns the local llama.cpp coordinator.
        // Its lifetime fence covers chat runs and is released after shutdown.
        let lease = match lease {
            Some(lease) => lease,
            None => Lease::take(&app.profile, Workload::DistributedInference)?,
        };
        let process = match ManagedEngine::start_pool(
            &path,
            plan,
            EngineTuning {
                threads: inst.cpu_fixture.then_some(1),
                verbose: true,
                disable_flash_attention,
            },
            cancel.clone(),
        ) {
            Ok(process) => process,
            Err(error) => {
                lease.quiesced()?;
                return Err(error);
            }
        };
        let engine = Engine {
            process,
            address,
            lease,
            build: inst.build,
        };
        let ready = match engine
            .process
            .wait_health(address.port(), &key, || {
                tunnels.iter().map(|entry| let_stats(&entry.tunnel)).sum()
            })
            .await
        {
            Ok(ready) => ready,
            Err(error) => {
                engine.stop().await?;
                return Err(error);
            }
        };
        if check_loaded_placement {
            let placements = engine.process.placements();
            let all = (0..endpoints.len()).all(|slot| {
                let needle = format!("assigned to device RPC{slot},");
                placements.iter().any(|line| line.contains(&needle))
            });
            if !all {
                engine.stop().await?;
                return Err(io::Error::other(
                    "CPU RPC engines did not each receive model layers",
                ));
            }
        }
        if ready.stall_warning_seen {
            warnings.push("The engine continued after a transient loading stall".into());
        }
        let persisted=dev.service.replace_preference("pool",json!({"workers":requested,"localGpu":local_gpu,
            "model":settings::display_path(&model),"ollamaModel":input["ollamaModel"].as_str().unwrap_or_default(),
            "ctx":context,"skipIgpu":input["skipIgpu"]!=false}));
        if let Err(error) = persisted {
            engine.stop().await?;
            return Err(error);
        }
        Ok(ActivePool {
            managed: None,
            engine,
            tunnels,
            key,
            context: ready.context.unwrap_or(context),
            warnings,
            observed_devices,
        })
    }

    pub(super) async fn stop_pool(self: &Arc<Self>, app: &Arc<App>) -> io::Result<()> {
        let runner = self.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let _stop = runner.pool_stopping.lock().await;
            runner.stop_pool_owned(&app).await
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn stop_pool_owned(&self, app: &App) -> io::Result<()> {
        let mut control = self.pool.lock().await;
        if let Some(pending) = &control.pending {
            pending.cancel();
        }
        let active = control.active.take();
        *self.managed.lock().expect("managed model state") = None;
        control.error.clear();
        *self
            .owned_base
            .lock()
            .map_err(|_| io::Error::other("pool state unavailable"))? = None;
        drop(control);
        if let Some(active) = active {
            let base = active.base();
            let stopped = active.stop().await;
            restore_settings(app, Some(&base))?;
            stopped?;
        }
        Ok(())
    }

    pub(super) async fn use_pool(&self, app: &App) -> io::Result<Value> {
        let control = self.pool.lock().await;
        let active = control
            .active
            .as_ref()
            .filter(|p| p.engine.process.running())
            .ok_or_else(|| io::Error::other("pool is not running"))?;
        let mut runtime = app
            .runtime
            .lock()
            .map_err(|_| io::Error::other("Desktop settings unavailable"))?;
        let base = active.base();
        let mut next = runtime.settings.clone();
        if next["baseUrl"] != base || next["provider"] != "openai" {
            next["poolPrevious"] = json!({"provider":next["provider"],"baseUrl":next["baseUrl"],
                "apiKey":next["apiKey"],"model":next["model"],"context":next["context"]});
        }
        next["baseUrl"] = json!(base);
        next["provider"] = json!("openai");
        next["apiKey"] = json!(active.key);
        next["model"] = json!("pool");
        next["context"] = json!(active.context);
        app.store.save_settings(&next).map_err(io::Error::other)?;
        runtime.settings = next;
        Ok(settings::public(&runtime.settings))
    }

    pub(super) async fn snapshot(&self, app: &App, state: &mut Value) -> io::Result<()> {
        {
            let mut rpc = self.rpc.lock().await;
            if rpc.as_ref().is_some_and(|e| !e.process.running()) {
                *self
                    .peer_rpc
                    .lock()
                    .map_err(|_| io::Error::other("RPC state unavailable"))? = None;
                if let Some(old) = rpc.take() {
                    old.stop().await?;
                }
            }
            state["rpc"] = match rpc.as_ref() {
                Some(rpc) => {
                    json!({"running":true,"build":rpc.build,"error":"","log":rpc.process.log(40),"devices":[]})
                }
                None => json!({"running":false,"build":null,"error":"","log":[],"devices":[]}),
            };
        }
        let mut pool = self.pool.lock().await;
        if pool
            .active
            .as_ref()
            .is_some_and(|p| !p.engine.process.running())
        {
            *self
                .owned_base
                .lock()
                .map_err(|_| io::Error::other("pool state unavailable"))? = None;
            *self.managed.lock().expect("managed model state") = None;
            let exited = pool.active.take().expect("observed existing pool");
            let base = exited.base();
            pool.error = "Distributed inference engine stopped".into();
            restore_settings(app, Some(&base))?;
            exited.stop().await?;
        }
        if !state["pool"].is_object() {
            state["pool"] = json!({});
        }
        state["pool"]["state"] = json!(if pool.active.is_some() {
            "running"
        } else if pool.pending.is_some() {
            "loading"
        } else if pool.error.is_empty() {
            "stopped"
        } else {
            "error"
        });
        state["pool"]["error"] = json!(pool.error);
        state["pool"]["tunnels"] = json!([]);
        state["pool"]["devices"] = json!([]);
        state["pool"]["log"] = json!([]);
        state["pool"]["workers"] = state["pool"]["workers"]
            .as_array()
            .map_or(json!([]), |workers| json!(workers));
        if let Some(active) = pool.active.as_ref() {
            let devices=active.tunnels.iter().enumerate().map(|(worker, entry)|json!({
                "device":format!("RPC{worker}"),"name":entry.name,"kind":"rpc","worker":worker,"local":false,
                "description":entry.devices.first().map(|v|v["description"].clone()),"id":entry.id,"used":true,
                "totalMiB":entry.devices.first().map(|v|v["totalMiB"].clone()),
                "freeMiB":entry.devices.first().map(|v|v["freeMiB"].clone()),"link":entry.link
            })).collect::<Vec<_>>();
            state["pool"]["baseUrl"] = json!(active.base());
            state["pool"]["ctx"] = json!(active.context);
            state["pool"]["devices"] = json!(devices);
            state["pool"]["log"] = json!(
                active
                    .engine
                    .process
                    .log(40)
                    .into_iter()
                    .map(|line| line.replace(&active.key, "[redacted]"))
                    .collect::<Vec<_>>()
            );
            state["pool"]["placements"] = json!(active.engine.process.placements());
            state["pool"]["observedDevices"] = json!(active.observed_devices);
            state["pool"]["warnings"] = json!(active.warnings);
            state["pool"]["tunnels"] = json!(active.tunnels.iter().map(|entry|{
                let stats=entry.tunnel.stats();
                json!({"id":entry.id,"name":entry.name,"link":entry.link,"bytesUp":stats.bytes_up,
                    "bytesDown":stats.bytes_down,"stats":stats})
            }).collect::<Vec<_>>());
        }
        let selected = state["llama"]["path"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let inst = installation(app, &selected).map(|inst| {
            json!({
                "dir":settings::display_path(&inst.directory),"build":inst.build,
                "backend":if inst.cpu_fixture{"cpu"}else{"custom"},
                "rpcServer":inst.rpc,"llamaServer":inst.llama,
            })
        });
        if !state["llama"].is_object() {
            state["llama"] = json!({});
        }
        state["llama"]["path"] = json!(selected);
        state["llama"]["installed"] = json!(inst);
        state["llama"]["build"] = json!(BUILD);
        state["llama"]["supported"] = json!(AssetPlan::select("auto").is_some());
        let install = self.install.lock().await;
        state["llama"]["install"] = match &install.result {
            None if install.running => {
                json!({"state":"downloading","error":"","received":0,"expected":0})
            }
            Some(message) if !message.is_empty() => json!({"state":"error","error":message}),
            Some(_) => json!({"state":"done","error":""}),
            None => json!({"state":"idle","error":""}),
        };
        Ok(())
    }

    pub(super) async fn shutdown(self: &Arc<Self>, app: &Arc<App>) -> io::Result<()> {
        let pool = self.stop_pool(app).await;
        let pending = async {
            while self.pool.lock().await.pending.is_some() || self.install.lock().await.running {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let pending = tokio::time::timeout(Duration::from_secs(10), pending)
            .await
            .map_err(io::Error::other);
        let rpc = self.apply_rpc(app, "", false).await;
        pool.and(pending).and(rpc)
    }
}

fn let_stats(tunnel: &TunnelClient) -> u64 {
    let data = tunnel.stats();
    data.bytes_up.saturating_add(data.bytes_down)
}

pub(super) fn restore_settings(app: &App, endpoint: Option<&str>) -> io::Result<()> {
    let mut runtime = app
        .runtime
        .lock()
        .map_err(|_| io::Error::other("Desktop settings unavailable"))?;
    if !runtime.settings["poolPrevious"].is_object()
        || endpoint.is_some_and(|base| runtime.settings["baseUrl"] != base)
    {
        return Ok(());
    }
    let mut settings = runtime.settings.clone();
    let restored = settings
        .as_object_mut()
        .and_then(|v| v.remove("poolPrevious"))
        .and_then(|p| p.as_object().cloned())
        .ok_or_else(|| io::Error::other("invalid saved pool settings"))?;
    settings
        .as_object_mut()
        .expect("validated settings")
        .extend(restored.into_iter().filter(|(key, _)| {
            matches!(
                key.as_str(),
                "provider" | "baseUrl" | "apiKey" | "model" | "context"
            )
        }));
    app.store
        .save_settings(&settings)
        .map_err(io::Error::other)?;
    runtime.settings = settings;
    Ok(())
}

pub(super) fn select_installation(dev: &Devices, app: &App, input: &Value) -> io::Result<()> {
    let raw = input["path"].as_str().unwrap_or_default().trim();
    let directory = if raw.is_empty() {
        String::new()
    } else {
        let directory = custom_directory(app, raw)?;
        if locate(&directory, None, false).is_none() {
            return Err(io::Error::other(
                "no llama.cpp executable in the selected directory",
            ));
        }
        settings::display_path(&directory)
    };
    dev.service
        .replace_preference("llama", json!({"path":directory,"backend":"custom"}))
}

pub(super) async fn models(app: &App) -> io::Result<Value> {
    let dir = model_store(app);
    let mut models = Vec::new();
    if dir.is_dir() {
        let scan = dir.clone();
        models = tokio::task::spawn_blocking(move || gguf::scan_manifests(&scan))
            .await
            .map_err(io::Error::other)??;
    }
    let local = app
        .runtime
        .lock()
        .map_err(|_| io::Error::other("Desktop settings unavailable"))?
        .settings["ollamaUrl"]
        .clone();
    let refs=models.into_iter().map(|model|json!({"name":model.name,"path":settings::display_path(&model.path),"size":model.size,"source":model.source})).collect::<Vec<_>>();
    Ok(
        json!({"models":refs,"dir":settings::display_path(&dir),"blobs":settings::display_path(&dir.join("blobs")),
        "ollama":{"url":local,"reachable":false,"error":"","count":0}}),
    )
}

pub(super) fn resolve_model(app: &App, input: &Value) -> io::Result<Value> {
    let name = input["name"].as_str().unwrap_or_default();
    let model = gguf::resolve_ollama_model(&model_store(app), name)?;
    Ok(
        json!({"name":model.name,"path":settings::display_path(&model.path),"size":model.size,"source":model.source}),
    )
}
