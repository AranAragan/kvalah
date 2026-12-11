use super::{ApiError, ApiResult, App, Body, body, clock, generation, ok, settings};
use crate::ownership::Lease;
use hyper::{Method, Request, Response, StatusCode, body::Incoming};
use kvalah_inference::{
    Failure,
    lan::{self, Announcement, Discovery, LinkType, Modes},
    peer::{
        self, OBSERVATION_AUTHORITY_FIELDS, PeerClient, PeerConfig, PeerIdentity, PeerListener,
        PeerProvider, PeerService, PeerWorkloads, RegisteredPeer, WorkloadRequest,
    },
    peer_proxy::{AcquirePermit, LoopbackProxy, Permit},
    provider::{Dispatch, DispatchEvidence, Provider},
};
use kvalah_scheduler::Workload;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;

mod gguf_library;
mod gguf_routes;
mod runtime;
mod workspace_peers;

pub(super) use gguf_routes::handle as managed_gguf;
pub(super) use workspace_peers::handle as workspace_peers;

struct Surface {
    app: Weak<App>,
    runtime: Arc<Mutex<Value>>,
    engine: Arc<runtime::Runner>,
}

struct PeerPermit {
    lease: Option<Lease>,
    provider: Provider,
}

impl Permit for PeerPermit {
    fn record(&mut self, evidence: DispatchEvidence) -> Result<(), Failure> {
        if let Some(lease) = self.lease.as_mut() {
            lease
                .record_dispatch(evidence)
                .map_err(|_| Failure::ModelStreamInterrupted)?;
        }
        Ok(())
    }

    fn complete(self: Box<Self>, dispatch: Dispatch) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            let _ = generation::release_provider(self.lease, &self.provider, dispatch).await;
        })
    }
}

impl PeerWorkloads for Surface {
    fn runtime_info(&self) -> Value {
        let mut facts = self.runtime.lock().expect("peer observation").clone();
        facts["rpc"] = json!({"build":self.engine.rpc_build(),"devices":[]});
        facts
    }
    fn activity(&self) -> Value {
        json!({"active":[],"totalTokens":0})
    }
    fn rpc_address(&self) -> Option<SocketAddr> {
        self.engine.rpc_addr()
    }
    fn proxy(&self, work: WorkloadRequest) -> peer::PeerFuture {
        let Some(app) = self.app.upgrade() else {
            return Box::pin(async { peer::error(StatusCode::SERVICE_UNAVAILABLE, "Unavailable") });
        };
        let config = app.runtime.lock().expect("Desktop state").settings.clone();
        let endpoint = settings::endpoint(&config);
        let base = endpoint.base.clone();
        let Ok(proxy) = LoopbackProxy::new(endpoint) else {
            return Box::pin(async {
                peer::error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Local provider unavailable",
                )
            });
        };
        let provider = proxy.provider().clone();
        let acquire: AcquirePermit = Arc::new(move |deadline| {
            let app = app.clone();
            let base = base.clone();
            let provider = provider.clone();
            Box::pin(async move {
                let token = CancellationToken::new();
                let lease = tokio::time::timeout_at(
                    deadline,
                    generation::provider_permit(
                        &app,
                        &base,
                        &provider,
                        &token,
                        Workload::DistributedInference,
                    ),
                )
                .await
                .map_err(io::Error::other)?
                .map_err(|_| io::Error::other("resource unavailable"))?;
                let permit: Box<dyn Permit> = Box::new(PeerPermit { lease, provider });
                Ok(permit)
            })
        });
        proxy.run(work, Some(acquire))
    }
}

pub struct Devices {
    service: Arc<PeerService>,
    client: PeerClient,
    listener: tokio::sync::Mutex<Option<PeerListener>>,
    discovery: tokio::sync::Mutex<Option<Discovery>>,
    endpoint_events: mpsc::Sender<String>,
    endpoint_receiver: Mutex<Option<mpsc::Receiver<String>>>,
    check_gates: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    statuses: Mutex<HashMap<String, DeviceStatus>>,
    observation: Arc<Mutex<Value>>,
    engine: Arc<runtime::Runner>,
    model_changes: tokio::sync::Mutex<()>,
    peer_changes: tokio::sync::Mutex<()>,
}

struct DeviceStatus {
    binding: [Value; OBSERVATION_AUTHORITY_FIELDS.len()],
    observed: Instant,
    value: Value,
}

impl DeviceStatus {
    fn matches(&self, node: &Value) -> bool {
        OBSERVATION_AUTHORITY_FIELDS
            .iter()
            .zip(&self.binding)
            .all(|(key, value)| &node[*key] == value)
    }
}

fn trace_lan(stage: &str, id: &str, facts: impl FnOnce() -> Value) {
    if std::env::var_os("KVALAH_RUST07_LAN_TRACE").is_some() {
        eprintln!(
            "{}",
            json!({"event":"lan_recovery","stage":stage,"peer":id,"at_ms":clock(),"facts":facts()})
        );
    }
}

fn config(app: &App, tasks: bool, rpc: bool) -> PeerConfig {
    let settings = &app.runtime.lock().expect("Desktop state").settings;
    PeerConfig {
        tasks,
        rpc,
        provider: if settings["provider"] == "openai" {
            PeerProvider::Openai
        } else {
            PeerProvider::Ollama
        },
        response_minutes: settings["modelResponseTimeoutMinutes"]
            .as_u64()
            .unwrap_or(10) as u32,
    }
}

impl Devices {
    pub(super) fn managed_model(&self) -> Option<String> {
        self.engine.managed_model().map(|id| format!("gguf:{id}"))
    }

    pub(super) fn managed_provider(&self, id: &str, config: &mut Value) -> bool {
        self.engine.managed_provider(id, config)
    }

    pub fn open(app: &Arc<App>) -> io::Result<Self> {
        runtime::restore_settings(app, None)?;
        let observation = Arc::new(Mutex::new(
            json!({"runtimeVerified":false,"models":[],"memory":null}),
        ));
        let engine = Arc::new(runtime::Runner::default());
        let surface = Arc::new(Surface {
            app: Arc::downgrade(app),
            runtime: observation.clone(),
            engine: engine.clone(),
        });
        let identity = PeerIdentity {
            id: String::new(),
            name: "Kvalah".into(),
            version: app.version.clone(),
            platform: if cfg!(target_os = "macos") {
                "darwin"
            } else if cfg!(windows) {
                "win32"
            } else {
                std::env::consts::OS
            }
            .into(),
            arch: match std::env::consts::ARCH {
                "x86_64" => "x64",
                "aarch64" => "arm64",
                other => other,
            }
            .into(),
        };
        let service =
            PeerService::open(&app.profile, identity, config(app, false, false), surface)?;
        let (endpoint_events, endpoint_receiver) = mpsc::channel(64);
        Ok(Self {
            service: Arc::new(service),
            client: PeerClient::new()?,
            listener: tokio::sync::Mutex::new(None),
            discovery: tokio::sync::Mutex::new(None),
            endpoint_events,
            endpoint_receiver: Mutex::new(Some(endpoint_receiver)),
            check_gates: Mutex::new(HashMap::new()),
            statuses: Mutex::new(HashMap::new()),
            observation,
            engine,
            model_changes: tokio::sync::Mutex::new(()),
            peer_changes: tokio::sync::Mutex::new(()),
        })
    }

    pub fn owns_pool(&self, endpoint: &str) -> bool {
        self.engine.owns_pool(endpoint)
    }

    pub fn task_snapshot(&self) -> io::Result<(Value, Vec<Value>)> {
        let view = self.service.desktop_view()?;
        Ok((
            view["tasks"].clone(),
            view["nodes"].as_array().cloned().unwrap_or_default(),
        ))
    }

    pub async fn shutdown(&self, app: &Arc<App>) -> io::Result<()> {
        let mut stopped = Ok(());
        if let Some(listener) = self.listener.lock().await.take() {
            stopped = listener.close().await;
        }
        if let Some(discovery) = self.discovery.lock().await.take() {
            stopped = stopped.and(discovery.close().await);
        }
        stopped.and(self.engine.shutdown(app).await)
    }

    fn discovery_port() -> u16 {
        std::env::var("KVALAH_DISCOVERY_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(47318)
    }

    async fn discovery_targets() -> io::Result<Vec<SocketAddr>> {
        if let Some(test) = std::env::var("KVALAH_DISCOVERY_TARGET")
            .ok()
            .and_then(|value| value.parse::<Ipv4Addr>().ok())
        {
            Ok(vec![SocketAddr::from((test, Self::discovery_port()))])
        } else {
            Ok(lan::broadcast_targets(
                &lan::active_interfaces().await?,
                Self::discovery_port(),
            ))
        }
    }

    async fn discover(&self, app: &App, probe: bool) -> io::Result<Vec<Value>> {
        let targets = if probe {
            Self::discovery_targets().await?
        } else {
            Vec::new()
        };
        let mut state = self.discovery.lock().await;
        if state.is_none() {
            *state = Some(Discovery::bind_reporting(
                self.service.identity().id,
                SocketAddr::from((Ipv4Addr::UNSPECIFIED, Self::discovery_port())),
                app.shutdown.child_token(),
                Some(self.endpoint_events.clone()),
            )?);
        }
        if probe {
            state
                .as_ref()
                .expect("discovery opened")
                .probe(&targets)
                .await?;
            drop(state);
            tokio::time::sleep(Duration::from_millis(1200)).await;
            state = self.discovery.lock().await;
        }
        let paired = self
            .service
            .nodes()?
            .into_iter()
            .filter_map(|node| node["id"].as_str().map(str::to_owned))
            .collect::<std::collections::HashSet<_>>();
        let known = state.as_ref().map(Discovery::known).unwrap_or_default();
        Ok(known.into_iter().map(|record|json!({
            "id":record.announcement.id,"name":record.announcement.name,"address":record.address.ip().to_string(),
            "port":record.announcement.port,"version":record.announcement.version,"platform":record.announcement.platform,
            "modes":record.announcement.modes,"links":record.announcement.links.iter().map(|link|json!({"address":link.address,"type":link.kind})).collect::<Vec<_>>(),
            "link":record.link,"paired":paired.contains(&record.announcement.id)
        })).collect())
    }

    async fn refresh_observation(&self, app: &App) -> io::Result<()> {
        let settings = app.runtime.lock().expect("Desktop state").settings.clone();
        let mut endpoint = settings::endpoint(&settings);
        endpoint.local_only = true;
        let label = settings["provider"].clone();
        let found = match Provider::open(endpoint) {
            Ok(provider) => provider.models().await,
            Err(error) => Err(error),
        };
        let observed = found.is_ok();
        let models: Vec<_> = found
            .unwrap_or_default()
            .into_iter()
            .map(|item| item["name"].clone())
            .collect();
        *self.observation.lock().expect("peer observation") =
            json!({"runtimeVerified":observed,"models":models,"provider":label,"memory":null});
        Ok(())
    }

    pub fn background(&self, app: &Arc<App>) {
        let owner = Arc::downgrade(app);
        let shutdown = app.shutdown.clone();
        if let Some(events) = self
            .endpoint_receiver
            .lock()
            .expect("endpoint receiver")
            .take()
        {
            tokio::spawn(Self::observe_endpoints(
                owner.clone(),
                shutdown.clone(),
                events,
            ));
        }
        tokio::spawn(async move {
            if let Some(app) = owner.upgrade()
                && let Some(dev) = app.devices.get()
            {
                let _ = dev.share(&app, &Value::Null, true).await;
                if let Ok(nodes) = dev.service.nodes()
                    && nodes.iter().any(Self::recoverable)
                {
                    let _ = dev.discover(&app, false).await;
                    for node in nodes.iter().filter(|node| Self::recoverable(node)).take(8) {
                        if let Some(id) = node["id"].as_str() {
                            let _ = dev.endpoint_events.try_send(id.to_owned());
                        }
                    }
                }
            }
            let mut every = tokio::time::interval(Duration::from_secs(15));
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            every.tick().await;
            let mut next = 0;
            loop {
                tokio::select! {
                    biased;
                    ()=shutdown.cancelled()=>break,
                    _=every.tick()=>{}
                }
                let Some(app) = owner.upgrade() else {
                    break;
                };
                let Some(dev) = app.devices.get() else {
                    break;
                };
                let run = async {
                    let _ = dev.refresh_sharing(&app).await;
                    if let Ok(nodes) = dev.service.nodes() {
                        let enabled: Vec<_> = nodes
                            .iter()
                            .filter(|node| node["enabled"] != false && node["kind"] == "kvalah")
                            .collect();
                        if !enabled.is_empty() {
                            let _ = dev.discover(&app, true).await;
                            for offset in 0..enabled.len().min(8) {
                                let _ = dev.check(enabled[(next + offset) % enabled.len()]).await;
                            }
                            next = (next + 8) % enabled.len();
                        }
                    }
                };
                tokio::select! {
                    biased;
                    ()=shutdown.cancelled()=>break,
                    _=run=>{}
                }
            }
        });
    }

    fn recoverable(node: &Value) -> bool {
        node["enabled"] != false && node["kind"] == "kvalah" && !node["endpointProofKey"].is_null()
    }

    async fn observe_endpoints(
        owner: Weak<App>,
        shutdown: CancellationToken,
        mut events: mpsc::Receiver<String>,
    ) {
        let mut probes = JoinSet::<String>::new();
        let mut active = HashSet::new();
        let mut pending = HashSet::new();
        let mut retry_after = HashMap::new();
        loop {
            let id = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                finished = probes.join_next(), if !probes.is_empty() => {
                    let Some(Ok(id)) = finished else { continue };
                    active.remove(&id);
                    if !pending.remove(&id) { continue; }
                    id
                },
                Some(id) = events.recv(), if probes.len() < 4 => id,
            };
            if active.contains(&id) {
                pending.insert(id);
                continue;
            }
            let Some(app) = owner.upgrade() else { break };
            let Some(dev) = app.devices.get() else { break };
            let Ok(Some(node)) = dev.current_node(&id) else {
                continue;
            };
            if !Self::recoverable(&node) {
                continue;
            }
            let now = tokio::time::Instant::now();
            retry_after.retain(|_, until| *until > now);
            let ready = retry_after.get(&id).copied().unwrap_or(now);
            retry_after.insert(id.clone(), ready + Duration::from_secs(2));
            active.insert(id.clone());
            trace_lan(
                "endpoint_observed",
                &id,
                || json!({"deferred_ms":ready.saturating_duration_since(now).as_millis()}),
            );
            probes.spawn(async move {
                tokio::time::sleep_until(ready).await;
                if let Some(dev) = app.devices.get() {
                    let _ = dev.check(&node).await;
                }
                id
            });
        }
    }

    async fn refresh_sharing(&self, app: &App) -> io::Result<()> {
        let view = self.service.desktop_view()?;
        let share = &view["share"];
        let port = share["port"].as_u64().and_then(|p| u16::try_from(p).ok());
        let mut listener = self.listener.lock().await;
        let (Some(listener), Some(port)) = (listener.as_mut(), port) else {
            return Ok(());
        };
        let tasks = share["tasks"] == true;
        self.service
            .set_config(config(app, tasks, share["rpc"] == true))?;
        if tasks {
            self.refresh_observation(app).await?;
        }
        let interfaces = if std::env::var_os("KVALAH_PEER_BIND").is_some() {
            Vec::new()
        } else {
            let interfaces = lan::active_interfaces().await?;
            let candidates: Vec<_> = interfaces
                .iter()
                .map(|interface| SocketAddr::from((interface.address, port)))
                .collect();
            let _ = listener.add(&candidates).await;
            interfaces
                .into_iter()
                .filter(|interface| {
                    listener
                        .endpoints()
                        .contains(&SocketAddr::from((interface.address, port)))
                })
                .map(|interface| lan::Link {
                    address: interface.address,
                    kind: interface.kind,
                })
                .collect()
        };
        if let Some(discovery) = self.discovery.lock().await.as_ref() {
            let identity = self.service.identity();
            discovery.set_advertisement(Some(Announcement {
                id: identity.id,
                name: identity.name,
                version: identity.version,
                platform: identity.platform,
                port,
                modes: Modes {
                    tasks,
                    rpc: self.engine.rpc_addr().is_some(),
                },
                links: interfaces,
            }))?;
            discovery
                .announce(&Self::discovery_targets().await?)
                .await?;
        }
        Ok(())
    }

    async fn share(&self, app: &Arc<App>, input: &Value, restoring: bool) -> io::Result<()> {
        let app = app.clone();
        let input = input.clone();
        // An accepted sharing transition owns its listener and engine through completion.
        // A lost HTTP connection cannot drop the engine before it reports quiescence.
        tokio::spawn(async move {
            let dev = app
                .devices
                .get()
                .ok_or_else(|| io::Error::other("devices unavailable"))?;
            dev.share_owned(&app, &input, restoring).await
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn share_owned(&self, app: &App, input: &Value, restoring: bool) -> io::Result<()> {
        let mut listener = self.listener.lock().await;
        if app.shutdown.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "sharing is shutting down",
            ));
        }
        let previous = self.service.desktop_view()?;
        let enabled = input["enabled"]
            .as_bool()
            .or(previous["share"]["enabled"].as_bool())
            .unwrap_or(false);
        if restoring && (!enabled || listener.is_some()) {
            return Ok(());
        }
        let tasks = input["tasks"]
            .as_bool()
            .or(previous["share"]["tasks"].as_bool())
            .unwrap_or(true);
        let rpc = input["rpc"]
            .as_bool()
            .or(previous["share"]["rpc"].as_bool())
            .unwrap_or(false);
        let port = input["port"]
            .as_u64()
            .or(previous["share"]["port"].as_u64())
            .unwrap_or(47317);
        if !(1024..=65535).contains(&port) {
            return Err(io::Error::other("invalid peer port"));
        }
        if let Some(name) = input["name"].as_str() {
            self.service.rename(name)?;
        }
        let port = port as u16;
        if let Some(old) = listener.take() {
            old.close().await?;
        }
        self.service.set_config(config(app, tasks, rpc))?;
        self.discover(app, false).await?;
        let udp = self.discovery.lock().await;
        if let Some(discovery) = udp.as_ref() {
            discovery.set_advertisement(None)?;
        }
        if enabled {
            let mut addresses = Vec::new();
            if let Ok(explicit) = std::env::var("KVALAH_PEER_BIND") {
                let ip = explicit.parse::<Ipv4Addr>().map_err(io::Error::other)?;
                if !ip.is_loopback() {
                    return Err(io::Error::other("explicit lab bind must use loopback"));
                }
                addresses.push(SocketAddr::from((ip, port)));
            } else {
                addresses.extend(
                    lan::active_interfaces()
                        .await?
                        .into_iter()
                        .map(|interface| SocketAddr::from((interface.address, port))),
                );
                if addresses.is_empty() {
                    addresses.push(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
                }
            }
            if tasks {
                self.refresh_observation(app).await?;
            }
            let running =
                PeerListener::bind(&addresses, self.service.clone(), app.shutdown.child_token())
                    .await?;
            self.engine
                .apply_rpc(
                    app,
                    previous["llama"]["path"].as_str().unwrap_or_default(),
                    rpc,
                )
                .await?;
            let identity = self.service.identity();
            if let Some(discovery) = udp.as_ref() {
                let interfaces = if std::env::var_os("KVALAH_PEER_BIND").is_some() {
                    Vec::new()
                } else {
                    lan::active_interfaces()
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|interface| {
                            running
                                .endpoints()
                                .contains(&SocketAddr::from((interface.address, port)))
                        })
                        .map(|interface| lan::Link {
                            address: interface.address,
                            kind: interface.kind,
                        })
                        .collect()
                };
                discovery.set_advertisement(Some(Announcement {
                    id: identity.id,
                    name: identity.name,
                    version: identity.version,
                    platform: identity.platform,
                    port,
                    modes: Modes { tasks, rpc },
                    links: interfaces,
                }))?;
                if let Ok(targets) = Self::discovery_targets().await {
                    let _ = discovery.announce(&targets).await;
                }
            }
            *listener = Some(running);
        } else {
            self.engine.apply_rpc(app, "", false).await?;
        }
        self.service.configure_share(enabled, port)?;
        Ok(())
    }

    async fn probe_registered(&self, node: &Value) -> io::Result<(RegisteredPeer, Value, String)> {
        let id = node["id"]
            .as_str()
            .filter(|id| lan::valid_id(id))
            .ok_or_else(|| io::Error::other("missing identity"))?;
        let token = node["token"]
            .as_str()
            .ok_or_else(|| io::Error::other("missing pairing token"))?;
        let pinned = if node["endpointProofKey"].is_null() {
            None
        } else {
            Some(
                node["endpointProofKey"]
                    .as_str()
                    .ok_or_else(|| io::Error::other("invalid endpoint proof key"))?,
            )
        };
        let original = node["url"].as_str().unwrap_or_default();
        let preferred = node["link"].as_str().unwrap_or("other");
        let mut targets = Vec::new();
        let own_id = self.service.identity().id;
        let mut observed = Vec::new();
        if pinned.is_some() {
            let candidates = self
                .discovery
                .lock()
                .await
                .as_ref()
                .map(|discovery| discovery.endpoint_candidates(id))
                .unwrap_or_default();
            for (address, link) in candidates.into_iter().take(8) {
                let kind = match link {
                    LinkType::Thunderbolt => "thunderbolt",
                    LinkType::Ethernet => "ethernet",
                    LinkType::Wifi => "wifi",
                    LinkType::Vpn => "vpn",
                    LinkType::Other => "other",
                };
                observed.push((format!("http://{address}"), kind));
            }
            // The previously verified endpoint remains preferred while it is still announced.
            // Allow one newly observed address ahead of it, leaving the original as a bounded fallback.
            if !observed.is_empty() && !observed.iter().any(|(url, _)| url == original) {
                targets.push(observed.remove(0));
            }
        }
        targets.push((original.to_owned(), preferred));
        targets.extend(observed);
        if pinned.is_some() {
            targets.extend(
                node["links"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(8)
                    .filter_map(|link| {
                        Some((
                            link["url"].as_str()?.to_owned(),
                            link["type"].as_str().unwrap_or("other"),
                        ))
                    }),
            );
        }
        let mut attempted = std::collections::HashSet::new();
        let started = Instant::now();
        let stop = tokio::time::Instant::now() + Duration::from_secs(8);
        for (url, kind) in targets {
            if !attempted.insert(url.clone()) {
                continue;
            }
            let saved = url == original;
            let tries = if saved && pinned.is_some() { 2 } else { 1 };
            for attempt in 1..=tries {
                let attempt_started = Instant::now();
                let probe = async {
                    let address = PeerClient::resolve(&url).await?;
                    let peer = RegisteredPeer {
                        address,
                        id: id.into(),
                        token: token.to_owned(),
                    };
                    trace_lan(
                        "endpoint_resolved",
                        id,
                        || json!({"saved":saved,"attempt":attempt}),
                    );
                    // Only the previously stored address is eligible for legacy discovery.
                    let info = if let Some(key) = pinned {
                        self.client.confirm_endpoint(&peer, &own_id, key).await?
                    } else {
                        self.client.info(&peer).await?
                    };
                    Ok::<_, io::Error>((peer, info))
                };
                let limit = (tokio::time::Instant::now() + Duration::from_millis(2500)).min(stop);
                let failure = match tokio::time::timeout_at(limit, probe).await {
                    Ok(Ok((peer, info))) => {
                        trace_lan(
                            "identity_verified",
                            id,
                            || json!({"saved":saved,"attempt":attempt,"elapsed_ms":started.elapsed().as_millis()}),
                        );
                        return Ok((peer, info, kind.to_owned()));
                    }
                    Err(_) => "timeout",
                    Ok(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied => {
                        "identity_rejected"
                    }
                    Ok(Err(error))
                        if error
                            .get_ref()
                            .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
                            .is_some_and(|network| {
                                network.is_connect() || network.is_timeout()
                            }) =>
                    {
                        "transport"
                    }
                    Ok(Err(_)) => "invalid_response",
                };
                trace_lan(
                    "proof_attempt_failed",
                    id,
                    || json!({"saved":saved,"attempt":attempt,"reason":failure,"elapsed_ms":attempt_started.elapsed().as_millis()}),
                );
                if attempt == tries || !matches!(failure, "timeout" | "transport") {
                    break;
                }
                let retry = tokio::time::Instant::now() + Duration::from_millis(150);
                if retry >= stop {
                    break;
                }
                tokio::time::sleep_until(retry).await;
            }
            if tokio::time::Instant::now() >= stop {
                break;
            }
        }
        Err(io::Error::other(
            "Paired device unavailable or identity could not be confirmed",
        ))
    }

    fn current_node(&self, id: &str) -> io::Result<Option<Value>> {
        Ok(self
            .service
            .nodes()?
            .into_iter()
            .find(|node| node["id"] == id))
    }

    fn save_status(&self, id: &str, node: &Value, value: Value) {
        self.statuses.lock().expect("peer status").insert(
            id.to_owned(),
            DeviceStatus {
                binding: OBSERVATION_AUTHORITY_FIELDS.map(|key| node[key].clone()),
                observed: Instant::now(),
                value,
            },
        );
    }

    async fn check(&self, node: &Value) -> io::Result<()> {
        let id = node["id"]
            .as_str()
            .ok_or_else(|| io::Error::other("missing identity"))?;
        let started = Instant::now();
        let gate = {
            let mut gates = self.check_gates.lock().expect("peer check gates");
            gates.retain(|_, gate| gate.strong_count() > 0);
            match gates.get(id).and_then(Weak::upgrade) {
                Some(gate) => gate,
                None => {
                    let gate = Arc::new(tokio::sync::Mutex::new(()));
                    gates.insert(id.to_owned(), Arc::downgrade(&gate));
                    gate
                }
            }
        };
        let _gate = gate.lock().await;
        let Some(node) = self.current_node(id)? else {
            return Ok(());
        };
        if node["enabled"] == false
            || self
                .statuses
                .lock()
                .expect("peer status")
                .get(id)
                .is_some_and(|status| {
                    status.observed >= started
                        && status.value["connected"] == true
                        && status.matches(&node)
                })
        {
            return Ok(());
        }
        if matches!(node["kind"].as_str(), Some("ollama" | "openai")) {
            return self.check_bare(&node).await;
        }
        let mut status = json!({"online":false,"connected":false,"stale":true,"ready":false,"runtimeVerified":false,"modelAvailable":false,"models":[],"registered":true,"checkedAt":clock()});
        if let Some(last) = node.get("lastConfirmed") {
            status["lastConfirmed"] = last.clone()
        }
        match self.probe_registered(&node).await {
            Ok((peer, info, link)) => {
                let ready = info["runtimeVerified"] == true;
                let models = info["models"].as_array().cloned().unwrap_or_default();
                let model = ready && !models.is_empty();
                let share = info["share"]["tasks"] != false;
                status = json!({"online":true,"connected":true,"stale":false,"registered":true,
                    "runtimeVerified":ready,"modelAvailable":model,
                    "ready":model&&share&&node["tasks"]!=false&&node["enabled"]!=false,
                    "models":models,"info":info,"latencyMs":started.elapsed().as_millis(),"checkedAt":clock()});
                status["lastConfirmed"] = json!({"models":models,"at":clock(),"runtimeVerified":ready,
                    "tasksShared":share,"backend":node["backend"]});
                let mut updated = node.clone();
                updated["lastConfirmed"] = status["lastConfirmed"].clone();
                updated["backend"] = info["backend"].clone();
                updated["url"] = json!(format!("http://{}", peer.address));
                updated["link"] = json!(link);
                if node["endpointProofKey"].is_null()
                    && let Some(key) = PeerClient::endpoint_key(&info)
                {
                    updated["endpointProofKey"] = json!(key);
                }
                let mut links: Vec<_> = info["links"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(8)
                    .filter_map(|candidate| {
                        let address = candidate["address"].as_str()?.parse::<Ipv4Addr>().ok()?;
                        lan::private_ip(address.into()).then(|| {
                            json!({
                                "url":format!("http://{address}:{}",peer.address.port()),
                                "type":candidate["type"].as_str().unwrap_or("other"),
                            })
                        })
                    })
                    .collect();
                if !links
                    .iter()
                    .any(|candidate| candidate["url"] == updated["url"])
                {
                    links.push(json!({"url":updated["url"],"type":updated["link"]}));
                }
                // Do not write a completion from a probe which was in flight
                // through a concurrent revoke or pairing credential rotation.
                updated["links"] = json!(links);
                if !self.service.record_node_observation(id, &node, &updated)? {
                    trace_lan("registration_superseded", id, || json!({}));
                    return Ok(());
                }
                trace_lan(
                    "endpoint_persisted",
                    id,
                    || json!({"rebound":updated["url"] != node["url"],"elapsed_ms":started.elapsed().as_millis()}),
                );
                self.save_status(id, &updated, status);
                trace_lan(
                    "connected",
                    id,
                    || json!({"elapsed_ms":started.elapsed().as_millis()}),
                );
            }
            Err(_) => {
                status["error"] =
                    json!("Peer unavailable or device identity could not be confirmed");
                status["checkedAt"] = json!(clock());
                self.save_status(id, &node, status);
            }
        }
        Ok(())
    }

    async fn check_bare(&self, node: &Value) -> io::Result<()> {
        let id = node["id"]
            .as_str()
            .ok_or_else(|| io::Error::other("missing node identity"))?;
        let start = std::time::Instant::now();
        let (models, online) = match bare_provider(node) {
            Ok(provider) => match provider.models().await {
                Ok(rows) => (
                    rows.into_iter()
                        .map(|entry| entry["name"].clone())
                        .collect::<Vec<_>>(),
                    true,
                ),
                Err(_) => (vec![], false),
            },
            Err(_) => (vec![], false),
        };
        let pinned = node["model"].as_str().filter(|s| !s.is_empty());
        let capable = models.iter().any(|candidate| {
            pinned.is_none_or(|name| {
                candidate
                    .as_str()
                    .is_some_and(|model| canonical_model(model) == canonical_model(name))
            })
        });
        let checked = clock();
        let last = if online {
            json!({"models":models,"at":checked,"runtimeVerified":true,"tasksShared":true,"backend":node["kind"]})
        } else {
            node["lastConfirmed"].clone()
        };
        if online {
            let mut update = node.clone();
            update["lastConfirmed"] = last.clone();
            if !self.service.record_node_observation(id, node, &update)? {
                return Ok(());
            }
        }
        let status = json!({"registered":true,"online":online,"connected":online,"checkedAt":checked,
            "stale":!online&&!last.is_null(),"runtimeVerified":online,"modelAvailable":online&&capable,
            "ready":online&&capable&&node["tasks"]!=false&&node["enabled"]!=false,"lastConfirmed":last,
            "latencyMs":start.elapsed().as_millis(),"models":if online{json!(models)}else{last["models"].clone()},
            "error":if online{""}else{"Provider unavailable"}});
        self.save_status(id, node, status);
        Ok(())
    }

    async fn measure(&self, node: &Value) -> io::Result<()> {
        let id = node["id"]
            .as_str()
            .ok_or_else(|| io::Error::other("missing identity"))?;
        self.check(node).await?;
        let Some(node) = self.current_node(id)? else {
            return Ok(());
        };
        let (peer, _, _) = self.probe_registered(&node).await?;
        let observation = self.client.measure(&peer, 4 * 1024 * 1024).await;
        if let Some(status) = self.statuses.lock().expect("peer status").get_mut(id)
            && status.matches(&node)
        {
            status.value["link"] = match observation {
                Ok(value) => value,
                Err(_) => json!({"error":"Paired device measurement unavailable","at":clock()}),
            };
        }
        Ok(())
    }

    pub async fn generation_target(&self, id: &str, model: &str) -> io::Result<Value> {
        let invalid = || io::Error::other("peer or model unavailable");
        let node = self
            .service
            .nodes()?
            .into_iter()
            .find(|n| n["id"] == id && n["enabled"] != false && n["tasks"] != false)
            .ok_or_else(invalid)?;
        let configured = node["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(model);
        if matches!(node["kind"].as_str(), Some("ollama" | "openai")) {
            let models = bare_provider(&node)?
                .models()
                .await
                .map_err(|_| invalid())?;
            if !models.iter().any(|entry| {
                entry["name"]
                    .as_str()
                    .is_some_and(|name| canonical_model(name) == canonical_model(configured))
            }) {
                return Err(invalid());
            }
            return Ok(
                json!({"base":node["url"],"backend":node["kind"],"apiKey":node["apiKey"],"model":configured}),
            );
        }
        let (peer, info, _) = self.probe_registered(&node).await?;
        let present = info["models"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|entry| {
                entry
                    .as_str()
                    .or_else(|| entry["name"].as_str())
                    .is_some_and(|name| canonical_model(name) == canonical_model(configured))
            });
        if info["runtimeVerified"] != true || info["share"]["tasks"] != true || !present {
            return Err(invalid());
        }
        let openai = info["backend"] == "openai";
        Ok(json!({"base":format!("http://{}/peer/llm",peer.address),
            "backend":if openai{"openai"}else{"ollama"},"token":peer.token,"model":configured}))
    }

    async fn snapshot(&self, app: &App) -> io::Result<Value> {
        let discovered = self.discover(app, false).await;
        let listener = self.listener.lock().await;
        let listening = listener.is_some();
        let addresses = json!(listener.iter().flat_map(|l|l.endpoints()).map(|address|
            json!({"address":address.ip().to_string(),"port":address.port(),"type":"other"})).collect::<Vec<_>>());
        drop(listener);
        let mut state = {
            let statuses = self.statuses.lock().expect("peer status");
            self.service.desktop_view_with_status(|node| {
                let stored = node["id"]
                    .as_str()
                    .and_then(|key| statuses.get(key))
                    .filter(|status| {
                        status.observed.elapsed() < Duration::from_secs(60) && status.matches(node)
                    });
                Some(stored.map(|status| status.value.clone()).unwrap_or_else(|| {
                    let last = &node["lastConfirmed"];
                    json!({"online":null,"connected":false,"ready":false,"runtimeVerified":false,"modelAvailable":false,
                        "stale":!last.is_null(),"lastConfirmed":last,"registered":true,"models":last["models"].as_array().cloned().unwrap_or_default()})
                }))
            })?
        };
        state["share"]["listening"] = json!(listening);
        state["share"]["addresses"] = addresses;
        let identity = self.service.identity();
        state["self"] = json!({"id":identity.id,"name":identity.name,"version":identity.version,"arch":identity.arch,"platform":identity.platform});
        state["discovered"] = json!(discovered.as_ref().cloned().unwrap_or_default());
        state["discoveryError"] =
            json!(discovered.err().map(|e| e.to_string()).unwrap_or_default());
        state["activity"] = json!([]);
        if state["tasks"].is_null() {
            state["tasks"] = json!({"enabled":false,"localParallel":1})
        }
        self.engine.snapshot(app, &mut state).await?;
        Ok(state)
    }
}

pub async fn handle(
    app: Arc<App>,
    method: Method,
    path: &str,
    request: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    let dev = app.devices.get().ok_or_else(ApiError::internal)?;
    if method == Method::GET {
        return match path {
            "" => dev
                .snapshot(&app)
                .await
                .map(ok)
                .map_err(|_| ApiError::internal()),
            "/activity" => {
                let state = dev.snapshot(&app).await.map_err(|_| ApiError::internal())?;
                Ok(ok(
                    json!({"peers":[],"pool":{"state":state["pool"]["state"],"devices":state["pool"]["tunnels"]}}),
                ))
            }
            "/gguf" => runtime::models(&app).await.map(ok).map_err(|e| ApiError {
                detail: Some(e.to_string()),
                ..ApiError::bad("dev.err.modelMissing")
            }),
            _ => Err(ApiError::new(StatusCode::NOT_FOUND, "srv.notFound")),
        };
    }
    if method != Method::POST {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "srv.notFound"));
    }
    let input = body(request).await?;
    if path.starts_with("/pool/") && app.runtime.lock().expect("Desktop state").active.is_some() {
        return Err(ApiError::bad("busy.stopFirst"));
    }
    if path == "/pool/use" {
        return dev
            .engine
            .use_pool(&app)
            .await
            .map(ok)
            .map_err(|e| ApiError {
                detail: Some(e.to_string()),
                ..ApiError::bad("dev.err.poolNotRunning")
            });
    }
    if path == "/gguf/resolve" {
        return runtime::resolve_model(&app, &input)
            .map(ok)
            .map_err(|e| ApiError {
                detail: Some(e.to_string()),
                ..ApiError::bad("dev.err.modelMissing")
            });
    }
    let result:io::Result<()>=async{
        match path{
            "/discover"=>{dev.discover(&app,true).await?;}
            "/share"=>dev.share(&app,&input,false).await?,
            "/code"=>{dev.service.rotate_pairing_code()?;}
            "/hosts/revoke"=>dev.service.revoke(input["id"].as_str().unwrap_or_default())?,
            "/pair"=>{
                let address=PeerClient::resolve(input["address"].as_str().unwrap_or_default()).await?;
                let paired=dev.client.pair(address,&dev.service.identity(),input["code"].as_str().unwrap_or_default(),
                    input["id"].as_str()).await?;
                let peer=paired.peer;
                let name=paired.device["name"].as_str().unwrap_or("Kvalah");
                let node=json!({"id":peer.id,"name":name,"kind":"kvalah","url":format!("http://{}",peer.address),
                    "backend":paired.device["backend"],"enabled":true,"tasks":true,"memory":paired.device["share"]["rpc"]==true,"maxParallel":1,
                    "token":peer.token,"added":clock(),"endpointProofKey":PeerClient::endpoint_key(&paired.device)});
                dev.service.replace_node(&peer.id,Some(node.clone()))?;
                dev.check(&node).await?;
            }
            "/check"=>{
                for node in dev.service.nodes()?.into_iter().filter(|n|n["enabled"]!=false){
                    let _=dev.check(&node).await;
                }
            }
            "/add"=>{
                let kind=input["kind"].as_str().filter(|kind|matches!(*kind,"ollama"|"openai")).ok_or_else(||io::Error::other("Unknown device type"))?;
                let url=input["url"].as_str().unwrap_or_default().trim();
                let raw=if url.starts_with("http://")||url.starts_with("https://"){url.to_owned()}else{format!("http://{url}")};
                let mut parsed=url::Url::parse(&raw).map_err(io::Error::other)?;
                if kind=="ollama"&&parsed.port().is_none()&&parsed.scheme()=="http"{
                    parsed.set_port(Some(11434)).map_err(|_|io::Error::other("Invalid device port"))?;
                }
                let id=super::id().map_err(|_|io::Error::other("device identity unavailable"))?;
                let supplied=input["name"].as_str().filter(|s|!s.is_empty()).unwrap_or_else(||parsed.host_str().unwrap_or("Device"));
                let clean=supplied.chars().filter(|c|!c.is_control()&&*c!='<'&&*c!='>').collect::<String>();
                let name=super::chats::limit(clean.trim(),64);
                let node=json!({"id":id,"name":name,"kind":kind,"url":parsed.as_str().trim_end_matches('/'),"token":"",
                    "apiKey":input["apiKey"].as_str().unwrap_or_default(),"backend":kind,"enabled":true,"tasks":true,
                    "memory":false,"maxParallel":1,"added":clock()});
                bare_provider(&node)?;
                dev.service.replace_node(&id,Some(node.clone()))?;
                dev.check(&node).await?;
            }
            "/measure"=>{
                let requested=input["ids"].as_array();
                for node in dev.service.nodes()?.into_iter().filter(|node|{
                    node["enabled"]!=false&&node["kind"]=="kvalah"&&requested.is_none_or(|ids|ids.is_empty()||ids.contains(&node["id"]))
                }){
                    let _=dev.measure(&node).await;
                }
            }
            "/node"=>{
                let id=input["id"].as_str().unwrap_or_default();
                let mut node=dev.service.nodes()?.into_iter().find(|node|node["id"]==id).ok_or_else(||io::Error::other("device missing"))?;
                for key in ["tasks","enabled","memory"]{if let Some(value)=input[key].as_bool(){node[key]=json!(value)}}
                for key in ["model","name"]{if let Some(value)=input[key].as_str(){node[key]=json!(super::chats::limit(value,if key=="model"{200}else{64}))}}
                if let Some(n)=input["maxParallel"].as_u64(){node["maxParallel"]=json!(n.clamp(1,8))}
                dev.service.replace_node(id,Some(node))?;
                dev.statuses.lock().expect("peer status").remove(id);
            }
            "/remove"=>{
                let id=input["id"].as_str().unwrap_or_default();
                if let Some(node)=dev.service.nodes()?.into_iter().find(|node|node["id"]==id&&node["kind"]=="kvalah")
                    &&let Ok(address)=PeerClient::resolve(node["url"].as_str().unwrap_or_default()).await {
                    let _=dev.client.unpair(&RegisteredPeer{address,id:id.into(),token:node["token"].as_str().unwrap_or_default().into()}).await;
                }
                dev.service.replace_node(id,None)?;
                dev.statuses.lock().expect("peer status").remove(id);
            }
            "/tasks"=>{
                let current=dev.service.desktop_view()?;
                let enabled=input["enabled"].as_bool().or(current["tasks"]["enabled"].as_bool()).unwrap_or(false);
                let parallel=input["localParallel"].as_u64().or(current["tasks"]["localParallel"].as_u64()).unwrap_or(1).min(4);
                dev.service.replace_preference("tasks",json!({"enabled":enabled,"localParallel":parallel}))?;
            }
            "/llama/path"=>runtime::select_installation(dev,&app,&input)?,
            "/llama/install"=>dev.engine.install(app.clone(),input["backend"].as_str().unwrap_or("auto")).await?,
            "/pool/start"=>dev.engine.start_pool(app.clone(),input).await?,
            "/pool/stop"=>dev.engine.stop_pool(&app).await?,
            _=>return Err(io::Error::new(io::ErrorKind::NotFound,"unsupported native device route")),
        }
        Ok(())
    }.await;
    result.map_err(|e| ApiError {
        detail: Some(e.to_string()),
        ..ApiError::new(
            if e.kind() == io::ErrorKind::NotFound {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            },
            "srv.notFound",
        )
    })?;
    dev.snapshot(&app)
        .await
        .map(ok)
        .map_err(|_| ApiError::internal())
}

fn canonical_model(model: &str) -> &str {
    model.strip_suffix(":latest").unwrap_or(model)
}

fn bare_provider(node: &Value) -> io::Result<Provider> {
    let kind = match node["kind"].as_str() {
        Some("ollama") => kvalah_inference::provider::Kind::Ollama,
        Some("openai") => kvalah_inference::provider::Kind::Openai,
        _ => return Err(io::Error::other("unsupported device provider")),
    };
    Provider::open(kvalah_inference::provider::Endpoint {
        kind,
        base: node["url"].as_str().unwrap_or_default().to_owned(),
        api_key: node["apiKey"].as_str().unwrap_or_default().to_owned(),
        peer_token: String::new(),
        local_only: false,
    })
    .map_err(|_| io::Error::other("invalid device provider"))
}
