//! Peer HTTP and KVRPC1 on one listener. Raw engine RPC binds to loopback.
mod rebind;
use crate::{MAX_RESPONSE_MINUTES, lan};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode, body::Incoming, header, server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const MAGIC: &[u8] = b"KVRPC1 ";
const MAX_HELLO: usize = 200;
const MAX_CONNECTIONS: usize = 64;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
pub const OBSERVATION_AUTHORITY_FIELDS: [&str; 8] = [
    "kind",
    "url",
    "token",
    "endpointProofKey",
    "apiKey",
    "enabled",
    "tasks",
    "model",
];
const PAIR_WINDOW: Duration = Duration::from_secs(600);
const PAIR_PER_ADDRESS: usize = 5;
const PAIR_GLOBAL: usize = 30;
const MAX_HOSTS: usize = 512;
const PROFILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SPEED_BYTES: u64 = 64 * 1024 * 1024;
const PEER_TOKEN: &str = "x-kvalah-token";

pub type ResponseBody = UnsyncBoxBody<Bytes, io::Error>;
pub type PeerResponse = Response<ResponseBody>;
pub type PeerFuture = Pin<Box<dyn Future<Output = PeerResponse> + Send>>;

#[derive(Clone)]
pub struct PeerIdentity {
    pub id: String,
    pub name: String,
    pub version: String,
    pub platform: String,
    pub arch: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerProvider {
    Ollama,
    Openai,
}

impl PeerProvider {
    fn kind(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::Openai => "openai",
        }
    }

    fn allowed(self, method: &Method, path: &str) -> bool {
        match self {
            Self::Ollama => matches!(
                (method, path),
                (&Method::GET, "api/tags" | "api/ps" | "api/version")
                    | (&Method::POST, "api/chat" | "api/show")
            ),
            Self::Openai => matches!(
                (method, path),
                (&Method::GET, "models") | (&Method::POST, "chat/completions")
            ),
        }
    }
}

#[derive(Clone)]
pub struct PeerConfig {
    pub tasks: bool,
    pub rpc: bool,
    pub provider: PeerProvider,
    pub response_minutes: u32,
}

pub struct WorkloadRequest {
    pub method: Method,
    pub path: String,
    pub request: Request<Incoming>,
    pub deadline: tokio::time::Instant,
    pub generation: bool,
    pub host_id: String,
}

/// A Desktop resource owner supplies model observations and the admitted local
/// provider. The peer listener does not issue a separate GPU permit.
pub trait PeerWorkloads: Send + Sync {
    fn runtime_info(&self) -> Value;
    fn activity(&self) -> Value;
    fn rpc_address(&self) -> Option<SocketAddr>;
    fn proxy(&self, workload: WorkloadRequest) -> PeerFuture;
}

#[derive(Clone)]
pub struct RegisteredPeer {
    pub address: SocketAddr,
    pub id: String,
    pub token: String,
}

pub struct Paired {
    pub peer: RegisteredPeer,
    pub device: Value,
}

#[derive(Clone)]
pub struct PeerClient(reqwest::Client);

impl PeerClient {
    pub fn new() -> io::Result<Self> {
        Ok(Self(
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(CONNECT_TIMEOUT)
                .build()
                .map_err(io::Error::other)?,
        ))
    }

    /// Resolve a user-selected peer once. Subsequent requests use its exact IP.
    pub async fn resolve(address: &str) -> io::Result<SocketAddr> {
        let address = address.trim();
        let address = if address.starts_with("http://") {
            address.to_owned()
        } else {
            format!("http://{address}")
        };
        let endpoint = url::Url::parse(&address).map_err(io::Error::other)?;
        if endpoint.scheme() != "http"
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || !matches!(endpoint.path(), "/" | "")
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(io::Error::other("invalid peer address"));
        }
        let host = endpoint
            .host()
            .ok_or_else(|| io::Error::other("missing peer host"))?;
        let port = endpoint.port().unwrap_or(lan::PEER_PORT);
        let resolved = match host {
            url::Host::Ipv4(ip) => vec![SocketAddr::new(ip.into(), port)],
            url::Host::Ipv6(ip) => vec![SocketAddr::new(ip.into(), port)],
            url::Host::Domain(host) => {
                timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((host, port)))
                    .await??
                    .take(17)
                    .collect()
            }
        };
        if resolved.is_empty()
            || resolved.len() > 16
            || !resolved.iter().copied().all(valid_peer_address)
        {
            return Err(io::Error::other("peer addresses must be private"));
        }
        Ok(resolved[0])
    }

    pub async fn pair(
        &self,
        address: SocketAddr,
        identity: &PeerIdentity,
        code: &str,
        expected_id: Option<&str>,
    ) -> io::Result<Paired> {
        if !valid_peer_address(address)
            || !lan::valid_id(&identity.id)
            || normalized_code(code).len() != 12
        {
            return Err(io::Error::other("invalid peer pairing request"));
        }
        let reply = self
            .0
            .post(format!("http://{address}/peer/pair"))
            .json(&json!({"id":identity.id,"name":identity.name,"code":code}))
            .send()
            .await
            .map_err(io::Error::other)?;
        if reply.status() == StatusCode::FORBIDDEN {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid pairing code",
            ));
        }
        let value = bounded_json(reply).await?;
        let device = value
            .get("device")
            .filter(|v| v.is_object())
            .cloned()
            .ok_or_else(|| io::Error::other("peer pairing response has no device"))?;
        let id = device["id"]
            .as_str()
            .filter(|id| {
                lan::valid_id(id)
                    && *id != identity.id
                    && expected_id.is_none_or(|expected| expected == *id)
            })
            .ok_or_else(|| io::Error::other("peer identity changed"))?;
        let token = value["token"]
            .as_str()
            .filter(|token| valid_token(token))
            .ok_or_else(|| io::Error::other("peer pairing response has no token"))?;
        let peer = RegisteredPeer {
            address,
            id: id.to_owned(),
            token: token.to_owned(),
        };
        let device = self.info(&peer).await?;
        Ok(Paired { peer, device })
    }

    pub async fn info(&self, peer: &RegisteredPeer) -> io::Result<Value> {
        let info = self.request(peer, Method::GET, "/peer/info").await?;
        if info["app"] != "kvalah" || info["id"] != peer.id {
            return Err(io::Error::other("peer identity changed"));
        }
        Ok(info)
    }

    pub fn endpoint_key(info: &Value) -> Option<&str> {
        info["endpointProofKey"]
            .as_str()
            .filter(|key| rebind::valid_key(key))
    }

    /// Verify a candidate at its actual socket address before giving it an existing bearer token.
    pub async fn confirm_endpoint(
        &self,
        peer: &RegisteredPeer,
        local_id: &str,
        pinned_key: &str,
    ) -> io::Result<Value> {
        if !valid_token(&peer.token) || !rebind::valid_key(pinned_key) {
            return Err(io::Error::other("invalid stored endpoint authority"));
        }
        let challenge =
            rebind::Challenge::new(&peer.id, local_id, peer.address, &token_hash(&peer.token))?;
        let reply = self
            .0
            .post(format!("http://{}/peer/endpoint-proof", peer.address))
            .json(&challenge)
            .send()
            .await
            .map_err(io::Error::other)?;
        if matches!(
            reply.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid endpoint proof",
            ));
        }
        let proof: rebind::Proof = serde_json::from_value(bounded_json(reply).await?)?;
        challenge.verify(proof, pinned_key)
    }

    pub async fn activity(&self, peer: &RegisteredPeer) -> io::Result<Value> {
        self.request(peer, Method::GET, "/peer/activity").await
    }

    pub async fn measure(&self, peer: &RegisteredPeer, bytes: u32) -> io::Result<Value> {
        if bytes == 0
            || u64::from(bytes) > MAX_SPEED_BYTES
            || !valid_peer_address(peer.address)
            || !valid_token(&peer.token)
            || !lan::valid_id(&peer.id)
        {
            return Err(io::Error::other("invalid registered peer measurement"));
        }
        self.info(peer).await?;
        let mut rtt = [0.0_f64; 5];
        for latency in &mut rtt {
            let started = Instant::now();
            self.request(peer, Method::GET, "/peer/ping").await?;
            *latency = started.elapsed().as_secs_f64() * 1000.0;
        }
        rtt.sort_by(f64::total_cmp);
        let started = Instant::now();
        let mut value = header::HeaderValue::from_str(&peer.token).map_err(io::Error::other)?;
        value.set_sensitive(true);
        let mut reply = self
            .0
            .get(format!(
                "http://{}/peer/speedtest?bytes={bytes}",
                peer.address
            ))
            .header(PEER_TOKEN, value)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(io::Error::other)?;
        if !reply.status().is_success() {
            return Err(io::Error::other("peer transfer measurement failed"));
        }
        let mut received = 0_usize;
        while let Some(chunk) = reply.chunk().await.map_err(io::Error::other)? {
            received = received.saturating_add(chunk.len());
            if received > bytes as usize {
                return Err(io::Error::other("peer transfer exceeded requested size"));
            }
        }
        if received != bytes as usize {
            return Err(io::Error::other("peer transfer incomplete"));
        }
        let seconds = started.elapsed().as_secs_f64().max(0.001);
        let mbps = received as f64 / (1024.0 * 1024.0 * seconds);
        Ok(
            json!({"rttMs":(rtt[2]*10.0).round()/10.0,"rttP95Ms":rtt[4],"rttSamples":rtt.len(),
                "bitsPerSecond":(received as f64 * 8.0 / seconds).round(),
                "mbps":mbps.round(),"at":now_ms(),"measuredBytes":received}),
        )
    }

    pub async fn unpair(&self, peer: &RegisteredPeer) -> io::Result<()> {
        if self.request(peer, Method::POST, "/peer/unpair").await?["ok"] == true {
            Ok(())
        } else {
            Err(io::Error::other("peer did not acknowledge removal"))
        }
    }

    async fn request(
        &self,
        peer: &RegisteredPeer,
        method: Method,
        path: &str,
    ) -> io::Result<Value> {
        if !valid_peer_address(peer.address)
            || !valid_token(&peer.token)
            || !lan::valid_id(&peer.id)
        {
            return Err(io::Error::other("invalid registered peer"));
        }
        let mut header =
            hyper::header::HeaderValue::from_str(&peer.token).map_err(io::Error::other)?;
        header.set_sensitive(true);
        let reply = self
            .0
            .request(method, format!("http://{}{path}", peer.address))
            .header(PEER_TOKEN, header)
            .send()
            .await
            .map_err(io::Error::other)?;
        bounded_json(reply).await
    }
}

fn valid_peer_address(address: SocketAddr) -> bool {
    address.port() != 0 && lan::private_ip(address.ip())
}

async fn bounded_json(mut reply: reqwest::Response) -> io::Result<Value> {
    let status = reply.status();
    if !status.is_success() {
        return Err(io::Error::other(format!("peer returned HTTP {status}")));
    }
    const MAX: usize = 1 << 20;
    let mut body = Vec::new();
    while let Some(chunk) = reply.chunk().await.map_err(io::Error::other)? {
        if chunk.len() + body.len() > MAX {
            return Err(io::Error::other("peer response exceeded limit"));
        }
        body.extend(chunk);
    }
    serde_json::from_slice(&body).map_err(io::Error::other)
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Host {
    pub id: String,
    pub name: String,
    hash: String,
    pub address: IpAddr,
    pub created: u64,
    #[serde(rename = "lastSeen")]
    pub last_seen: u64,
    #[serde(flatten)]
    extra: HashMap<String, Value>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn secret<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)
        .map_err(|_| io::Error::other("cryptographic entropy unavailable"))?;
    Ok(bytes)
}

fn fresh_id() -> io::Result<String> {
    let mut b = secret::<16>()?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex(&b);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").expect("writing into String");
    }
    out
}

fn token_hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn valid_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

fn random_code() -> io::Result<String> {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut code = String::new();
    for (i, byte) in secret::<12>()?.into_iter().enumerate() {
        if i == 4 || i == 8 {
            code.push('-');
        }
        code.push(ALPHABET[usize::from(byte & 31)].into());
    }
    Ok(code)
}

fn normalized_code(value: &str) -> Vec<u8> {
    value
        .bytes()
        .map(|byte| match byte.to_ascii_uppercase() {
            b'O' => b'0',
            b'I' | b'L' => b'1',
            byte => byte,
        })
        .filter(u8::is_ascii_alphanumeric)
        .take(13)
        .collect()
}

fn same_code(actual: &str, proposed: &str) -> bool {
    let actual = normalized_code(actual);
    let proposed = normalized_code(proposed);
    actual.len() == 12 && proposed.len() == 12 && bool::from(actual.ct_eq(&proposed))
}

#[derive(Default)]
struct PairLimiter {
    global: VecDeque<Instant>,
    sources: HashMap<IpAddr, VecDeque<Instant>>,
}

impl PairLimiter {
    fn blocked(&mut self, remote: IpAddr, now: Instant) -> bool {
        let recent = |at: &Instant| now.saturating_duration_since(*at) < PAIR_WINDOW;
        self.global.retain(recent);
        self.sources.retain(|_, attempts| {
            attempts.retain(recent);
            !attempts.is_empty()
        });
        self.global.len() >= PAIR_GLOBAL
            || self
                .sources
                .get(&remote)
                .is_some_and(|attempts| attempts.len() >= PAIR_PER_ADDRESS)
    }

    fn fail(&mut self, remote: IpAddr, now: Instant) {
        self.global.push_back(now);
        self.sources.entry(remote).or_default().push_back(now);
    }

    fn reset(&mut self, remote: IpAddr) {
        self.sources.remove(&remote);
    }
}

#[cfg(test)]
mod pairing_window_tests {
    use super::*;
    #[test]
    fn a_success_resets_source_without_shortening_global_window() {
        let mut limiter = PairLimiter::default();
        let now = Instant::now();
        let source = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1));
        for _ in 0..PAIR_PER_ADDRESS {
            assert!(!limiter.blocked(source, now));
            limiter.fail(source, now);
        }
        assert!(limiter.blocked(source, now));
        limiter.reset(source);
        assert!(!limiter.blocked(source, now));
        for n in 0..(PAIR_GLOBAL - PAIR_PER_ADDRESS) {
            let other = IpAddr::V4(Ipv4Addr::new(127, 0, 1, n as u8));
            assert!(!limiter.blocked(other, now));
            limiter.fail(other, now);
        }
        assert!(limiter.blocked(source, now));
        assert!(!limiter.blocked(source, now + PAIR_WINDOW));
    }
}

struct ShareState {
    profile: Value,
    code: String,
    hosts: Vec<Host>,
    limiter: PairLimiter,
    proof_nonces: HashMap<String, Instant>,
}

pub struct PeerService {
    profile: Directory,
    _writer: std::fs::File,
    identity: PeerIdentity,
    config: Mutex<PeerConfig>,
    state: Mutex<ShareState>,
    workloads: Arc<dyn PeerWorkloads>,
    endpoint_key: rebind::EndpointKey,
}

impl PeerService {
    pub fn open(
        profile: &Path,
        mut identity: PeerIdentity,
        config: PeerConfig,
        workloads: Arc<dyn PeerWorkloads>,
    ) -> io::Result<Self> {
        let profile = Directory::open(profile).map_err(io::Error::other)?;
        let writer = profile
            .lock_file(".peer-profile-writer")
            .map_err(io::Error::other)?;
        writer.try_lock().map_err(io::Error::other)?;
        let mut value = match profile
            .read("devices.json", PROFILE_BYTES)
            .map_err(io::Error::other)?
        {
            Some(bytes) => serde_json::from_slice::<Value>(&bytes)?,
            None => json!({}),
        };
        if !value.is_object() || !valid_config(&config) {
            return Err(io::Error::other("invalid peer profile"));
        }
        if let Some(saved) = value["id"].as_str().filter(|id| lan::valid_id(id)) {
            if !identity.id.is_empty() && saved != identity.id {
                return Err(io::Error::other(
                    "configured peer identity differs from saved identity",
                ));
            }
            identity.id = saved.to_owned();
        } else if identity.id.is_empty() {
            identity.id = fresh_id()?;
        }
        if !lan::valid_id(&identity.id) {
            return Err(io::Error::other("invalid peer identity"));
        }
        identity.name = lan::clean(value["name"].as_str().unwrap_or(&identity.name), 64);
        value["id"] = json!(identity.id);
        value["name"] = json!(identity.name);
        if value["share"].is_null() {
            value["share"] = json!({});
        }
        if !value["share"].is_object() {
            return Err(io::Error::other("invalid pairing store"));
        }
        let share = &value["share"];
        let code = match share["code"]
            .as_str()
            .filter(|code| normalized_code(code).len() == 12)
        {
            Some(code) => code.to_owned(),
            None => random_code()?,
        };
        let hosts: Vec<Host> = if share["hosts"].is_null() {
            Vec::new()
        } else {
            serde_json::from_value(share["hosts"].clone())?
        };
        if hosts.len() > MAX_HOSTS
            || hosts
                .iter()
                .any(|h| !lan::valid_id(&h.id) || !valid_token(&h.hash))
        {
            return Err(io::Error::other("invalid pairing host roster"));
        }
        let endpoint_key = rebind::EndpointKey::open(&profile)?;
        let service = Self {
            profile,
            _writer: writer,
            identity,
            config: Mutex::new(config),
            state: Mutex::new(ShareState {
                profile: value,
                code,
                hosts,
                limiter: PairLimiter::default(),
                proof_nonces: HashMap::new(),
            }),
            workloads,
            endpoint_key,
        };
        let mut state = service
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?;
        service.persist(&mut state)?;
        drop(state);
        Ok(service)
    }

    pub fn identity(&self) -> PeerIdentity {
        let mut identity = self.identity.clone();
        if let Ok(profile) = self.state.lock()
            && let Some(name) = profile.profile["name"].as_str()
        {
            identity.name = name.to_owned();
        }
        identity
    }

    pub fn rename(&self, name: &str) -> io::Result<()> {
        let name = lan::clean(name, 64);
        if name.is_empty() {
            return Ok(());
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?;
        let mut proposed = state.profile.clone();
        proposed["name"] = json!(name);
        self.update_profile(&mut state, proposed)
    }

    pub fn pairing_code(&self) -> io::Result<String> {
        Ok(self
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?
            .code
            .clone())
    }

    /// Local Desktop view. Registered host credential hashes and remote
    /// connection credentials stay within the native profile owner.
    pub fn desktop_view(&self) -> io::Result<Value> {
        self.desktop_view_with_status(|_| None)
    }

    /// Bind status to the same registration read before its authority is redacted.
    pub fn desktop_view_with_status(
        &self,
        mut status_for: impl FnMut(&Value) -> Option<Value>,
    ) -> io::Result<Value> {
        let state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?;
        let mut share = state.profile["share"].clone();
        share["hosts"] = Value::Array(state.hosts.iter().map(|host| json!({
            "id":host.id,"name":host.name,"address":host.address,"created":host.created,"lastSeen":host.last_seen,
        })).collect());
        let mut nodes = read_nodes(&state)?;
        for node in &mut nodes {
            let status = status_for(node);
            if let Some(fields) = node.as_object_mut() {
                let paired = fields
                    .remove("token")
                    .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()));
                let key_set = fields
                    .remove("apiKey")
                    .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()));
                fields.insert("paired".into(), json!(paired));
                fields.insert("apiKeySet".into(), json!(key_set));
                if let Some(status) = status {
                    fields.insert("status".into(), status);
                }
            }
        }
        Ok(
            json!({"id":self.identity.id,"name":state.profile["name"],"share":share,"nodes":nodes,
            "tasks":state.profile["tasks"],"pool":state.profile["pool"],"llama":state.profile["llama"]}),
        )
    }

    /// A trusted native consumer can use these persisted credentials to contact
    /// already registered peers. Do not return these values to renderer IPC.
    pub fn nodes(&self) -> io::Result<Vec<Value>> {
        let state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?;
        read_nodes(&state)
    }

    pub fn replace_node(&self, id: &str, value: Option<Value>) -> io::Result<()> {
        if !lan::valid_id(id)
            || value
                .as_ref()
                .is_some_and(|node| !node.is_object() || node["id"] != id)
        {
            return Err(io::Error::other("invalid registered device update"));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?;
        let mut nodes = read_nodes(&state)?;
        if let Some(index) = nodes.iter().position(|old| old["id"] == id) {
            if let Some(value) = value {
                nodes[index] = value;
            } else {
                nodes.remove(index);
            }
        } else if let Some(value) = value {
            if nodes.len() >= MAX_HOSTS {
                return Err(io::Error::other("registered device limit reached"));
            }
            nodes.push(value);
        }
        let mut proposed = state.profile.clone();
        proposed["nodes"] = json!(nodes);
        self.update_profile(&mut state, proposed)
    }

    pub fn record_node_observation(
        &self,
        id: &str,
        expected: &Value,
        changes: &Value,
    ) -> io::Result<bool> {
        if !lan::valid_id(id) {
            return Err(io::Error::other("invalid registered observer identity"));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?;
        let mut nodes = read_nodes(&state)?;
        let Some(current) = nodes.iter_mut().find(|node| {
            node["id"] == id
                && OBSERVATION_AUTHORITY_FIELDS
                    .iter()
                    .all(|field| node[field] == expected[field])
        }) else {
            return Ok(false);
        };
        for key in [
            "lastConfirmed",
            "backend",
            "url",
            "link",
            "links",
            "endpointProofKey",
        ] {
            if let Some(value) = changes.get(key) {
                current[key] = value.clone();
            }
        }
        let mut proposed = state.profile.clone();
        proposed["nodes"] = json!(nodes);
        self.update_profile(&mut state, proposed)?;
        Ok(true)
    }

    pub fn configure_share(&self, enabled: bool, port: u16) -> io::Result<()> {
        if port == 0 {
            return Err(io::Error::other("invalid peer sharing port"));
        }
        let config = self
            .config
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?
            .clone();
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?;
        let mut proposed = state.profile.clone();
        let share = &mut proposed["share"];
        share["enabled"] = json!(enabled);
        share["port"] = json!(port);
        share["tasks"] = json!(config.tasks);
        share["rpc"] = json!(config.rpc);
        self.update_profile(&mut state, proposed)
    }

    pub fn replace_preference(&self, name: &str, value: Value) -> io::Result<()> {
        if !matches!(name, "tasks" | "pool" | "llama") || !value.is_object() {
            return Err(io::Error::other("invalid device preference"));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?;
        let mut proposed = state.profile.clone();
        proposed[name] = value;
        self.update_profile(&mut state, proposed)
    }

    fn update_profile(&self, state: &mut ShareState, proposed: Value) -> io::Result<()> {
        let old = std::mem::replace(&mut state.profile, proposed);
        if let Err(error) = self.persist(state) {
            state.profile = old;
            return Err(error);
        }
        Ok(())
    }

    pub fn set_config(&self, config: PeerConfig) -> io::Result<()> {
        if !valid_config(&config) {
            return Err(io::Error::other("invalid peer configuration"));
        }
        *self
            .config
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))? = config;
        Ok(())
    }

    pub fn rotate_pairing_code(&self) -> io::Result<String> {
        let code = random_code()?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?;
        let old = std::mem::replace(&mut state.code, code.clone());
        if let Err(error) = self.persist(&mut state) {
            state.code = old;
            return Err(error);
        }
        Ok(code)
    }

    pub fn revoke(&self, id: &str) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?;
        let mut hosts = state.hosts.clone();
        hosts.retain(|host| host.id != id);
        self.save_hosts(&mut state, hosts)
    }

    fn save_hosts(&self, state: &mut ShareState, hosts: Vec<Host>) -> io::Result<()> {
        let old = std::mem::replace(&mut state.hosts, hosts);
        if let Err(error) = self.persist(state) {
            state.hosts = old;
            return Err(error);
        }
        Ok(())
    }

    fn persist(&self, state: &mut ShareState) -> io::Result<()> {
        let mut value = state.profile.clone();
        value["share"]["code"] = json!(state.code);
        value["share"]["hosts"] = json!(state.hosts);
        let encoded = serde_json::to_vec(&value)?;
        if encoded.len() as u64 > PROFILE_BYTES {
            return Err(io::Error::other("pairing store exceeds size limit"));
        }
        self.profile
            .replace("devices.json", &encoded)
            .map_err(io::Error::other)?;
        state.profile = value;
        Ok(())
    }

    fn authorized(&self, token: &str, remote: IpAddr) -> Option<String> {
        if !valid_token(token) {
            return None;
        }
        let hash = token_hash(token);
        let mut state = self.state.lock().ok()?;
        let host = state
            .hosts
            .iter_mut()
            .find(|h| bool::from(h.hash.as_bytes().ct_eq(hash.as_bytes())))?;
        host.address = remote;
        host.last_seen = now_ms();
        Some(host.id.clone())
    }

    fn info(&self, config: &PeerConfig) -> Value {
        let identity = self.identity();
        let mut facts = self.workloads.runtime_info();
        if !facts.is_object() {
            facts = json!({});
        }
        facts["app"] = json!("kvalah");
        facts["id"] = json!(identity.id);
        facts["endpointProofKey"] = json!(self.endpoint_key.public_key());
        facts["name"] = json!(identity.name);
        facts["version"] = json!(self.identity.version);
        facts["platform"] = json!(self.identity.platform);
        facts["arch"] = json!(self.identity.arch);
        facts["backend"] = json!(config.provider.kind());
        facts["share"] = json!({"tasks": config.tasks, "rpc": config.rpc});
        if !config.tasks {
            facts["models"] = json!([]);
            facts["runtimeVerified"] = json!(false);
            if let Some(object) = facts.as_object_mut() {
                object.remove("running");
            }
        }
        if !facts["rpc"].is_object() {
            facts["rpc"] = json!({});
        }
        facts["rpc"]["running"] = json!(config.rpc && self.rpc_address().is_some());
        facts
    }

    fn rpc_address(&self) -> Option<SocketAddr> {
        self.workloads
            .rpc_address()
            .filter(|addr| addr.ip().is_loopback() && addr.port() != 0)
    }

    fn pair(&self, proposed: &Value, remote: IpAddr) -> io::Result<PairResult> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("peer state unavailable"))?;
        let now = Instant::now();
        if state.limiter.blocked(remote, now) {
            return Ok(PairResult::Limited);
        }
        if !same_code(&state.code, proposed["code"].as_str().unwrap_or_default()) {
            state.limiter.fail(remote, now);
            return Ok(PairResult::InvalidCode);
        }
        state.limiter.reset(remote);
        let id = match proposed["id"].as_str().filter(|id| lan::valid_id(id)) {
            Some(id) => id.to_owned(),
            None => fresh_id()?,
        };
        let token = hex(&secret::<32>()?);
        let mut hosts = state.hosts.clone();
        hosts.retain(|host| host.id != id);
        if hosts.len() >= MAX_HOSTS {
            return Ok(PairResult::Limited);
        }
        let name = lan::clean(proposed["name"].as_str().unwrap_or_default(), 64);
        let stamp = now_ms();
        hosts.push(Host {
            id,
            name: if name.is_empty() {
                remote.to_string()
            } else {
                name
            },
            hash: token_hash(&token),
            address: remote,
            created: stamp,
            last_seen: stamp,
            extra: HashMap::new(),
        });
        self.save_hosts(&mut state, hosts)?;
        Ok(PairResult::Paired(token))
    }

    fn endpoint_proof(
        &self,
        challenge: &rebind::Challenge,
        local: SocketAddr,
        remote: IpAddr,
        config: &PeerConfig,
    ) -> io::Result<rebind::Proof> {
        let unauthorized =
            || io::Error::new(io::ErrorKind::PermissionDenied, "invalid endpoint proof");
        if challenge.claim.server != self.identity.id || challenge.claim.endpoint != local {
            return Err(unauthorized());
        }
        {
            let mut roster = self.state.lock().map_err(|_| unauthorized())?;
            let host = roster
                .hosts
                .iter()
                .position(|host| host.id == challenge.claim.client)
                .ok_or_else(unauthorized)?;
            challenge.authorize(&roster.hosts[host].hash)?;
            let now = Instant::now();
            let lifetime = Duration::from_millis(2 * rebind::WINDOW_MS);
            roster
                .proof_nonces
                .retain(|_, seen| now.duration_since(*seen) < lifetime);
            if roster.proof_nonces.len() >= 4096
                || roster.proof_nonces.contains_key(&challenge.claim.nonce)
            {
                return Err(unauthorized());
            }
            roster
                .proof_nonces
                .insert(challenge.claim.nonce.clone(), now);
            roster.hosts[host].address = remote;
            roster.hosts[host].last_seen = now_ms();
        }
        self.endpoint_key.prove(challenge, self.info(config))
    }

    async fn route(
        &self,
        request: Request<Incoming>,
        remote: IpAddr,
        local: SocketAddr,
    ) -> PeerResponse {
        let config = match self.config.lock() {
            Ok(config) => config.clone(),
            Err(_) => {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "peer configuration unavailable",
                );
            }
        };
        let path = request.uri().path();
        if request.uri().scheme().is_some() || request.uri().authority().is_some() {
            return error(StatusCode::BAD_REQUEST, "invalid peer request");
        }
        if path == "/peer/endpoint-proof" && request.method() == Method::POST {
            let invalid = || error(StatusCode::UNAUTHORIZED, "invalid endpoint proof");
            let body = timeout(
                Duration::from_secs(3),
                Limited::new(request.into_body(), 4096).collect(),
            )
            .await;
            let Ok(Ok(body)) = body else {
                return invalid();
            };
            let Ok(challenge) = serde_json::from_slice(&body.to_bytes()) else {
                return invalid();
            };
            return match self.endpoint_proof(&challenge, local, remote, &config) {
                Ok(proof) => response(StatusCode::OK, json!(proof)),
                Err(_) => invalid(),
            };
        }
        if path == "/peer/pair" && request.method() == Method::POST {
            let body = timeout(
                Duration::from_secs(5),
                Limited::new(request.into_body(), 4096).collect(),
            )
            .await;
            let Ok(Ok(body)) = body else {
                return error(StatusCode::BAD_REQUEST, "invalid pairing request");
            };
            let Ok(proposed) = serde_json::from_slice::<Value>(&body.to_bytes()) else {
                return error(StatusCode::BAD_REQUEST, "invalid pairing request");
            };
            return match self.pair(&proposed, remote) {
                Ok(PairResult::Paired(token)) => response(
                    StatusCode::OK,
                    json!({"token":token,"device":self.info(&config)}),
                ),
                Ok(PairResult::InvalidCode) => error(StatusCode::FORBIDDEN, "invalid pairing code"),
                Ok(PairResult::Limited) => error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "too many attempts, try again later",
                ),
                Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "pairing store unavailable"),
            };
        }
        let Some(host_id) = request
            .headers()
            .get(PEER_TOKEN)
            .and_then(|token| token.to_str().ok())
            .and_then(|token| self.authorized(token, remote))
        else {
            return error(StatusCode::UNAUTHORIZED, "unauthorized");
        };
        match (request.method(), path) {
            (&Method::GET, "/peer/info") => return response(StatusCode::OK, self.info(&config)),
            (&Method::GET, "/peer/activity") => {
                return response(StatusCode::OK, self.workloads.activity());
            }
            (&Method::GET, "/peer/ping") => {
                return response(StatusCode::OK, json!({"t": now_ms()}));
            }
            (&Method::GET, "/peer/speedtest") => return speedtest(request.uri().query()),
            (&Method::POST, "/peer/unpair") => {
                return match self.revoke(&host_id) {
                    Ok(()) => response(StatusCode::OK, json!({"ok": true})),
                    Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "pairing store unavailable"),
                };
            }
            _ => {}
        }
        let Some(path) = path.strip_prefix("/peer/llm/") else {
            return error(StatusCode::NOT_FOUND, "not found");
        };
        if !config.tasks {
            return error(StatusCode::FORBIDDEN, "task sharing is off on this device");
        }
        if !config.provider.allowed(request.method(), path) {
            return error(StatusCode::NOT_FOUND, "not allowed");
        }
        let generation = matches!(path, "api/chat" | "chat/completions");
        let budget = if generation {
            let millis = match request.headers().get("x-kvalah-model-budget-ms") {
                Some(value) => value.to_str().ok().and_then(|v| v.parse::<u32>().ok()),
                None => Some(config.response_minutes * 60_000),
            };
            let Some(millis) = millis.filter(|v| (1..=MAX_RESPONSE_MINUTES * 60_000).contains(v))
            else {
                return error(StatusCode::BAD_REQUEST, "Invalid generation time budget");
            };
            Duration::from_millis(millis.into())
        } else {
            Duration::from_secs(8)
        };
        let deadline = tokio::time::Instant::now() + budget;
        let workload = WorkloadRequest {
            method: request.method().clone(),
            path: path.to_owned(),
            request,
            deadline,
            generation,
            host_id,
        };
        match tokio::time::timeout_at(deadline, self.workloads.proxy(workload)).await {
            Ok(reply) => reply,
            Err(_) if generation => {
                response(StatusCode::GATEWAY_TIMEOUT, json!({"code":"MODEL_TIMEOUT"}))
            }
            Err(_) => error(StatusCode::GATEWAY_TIMEOUT, "local model server timed out"),
        }
    }
}

fn read_nodes(state: &ShareState) -> io::Result<Vec<Value>> {
    match &state.profile["nodes"] {
        Value::Null => Ok(Vec::new()),
        Value::Array(nodes) if nodes.len() <= MAX_HOSTS => Ok(nodes.clone()),
        _ => Err(io::Error::other("invalid registered device database")),
    }
}

fn valid_config(config: &PeerConfig) -> bool {
    (1..=MAX_RESPONSE_MINUTES).contains(&config.response_minutes)
}

enum PairResult {
    Paired(String),
    InvalidCode,
    Limited,
}

pub fn response(code: StatusCode, value: Value) -> PeerResponse {
    Response::builder()
        .status(code)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(
            Full::new(value.to_string().into())
                .map_err(|never| match never {})
                .boxed_unsync(),
        )
        .expect("valid peer JSON response")
}

pub fn error(code: StatusCode, message: &str) -> PeerResponse {
    response(code, json!({"error":message}))
}

struct SpeedTest(u64);
impl hyper::body::Body for SpeedTest {
    type Data = Bytes;
    type Error = io::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, io::Error>>> {
        static CHUNK: [u8; 64 * 1024] = [0; 64 * 1024];
        let size = self.0.min(CHUNK.len() as u64) as usize;
        self.0 -= size as u64;
        std::task::Poll::Ready(
            (size > 0).then(|| Ok(hyper::body::Frame::data(Bytes::from_static(&CHUNK[..size])))),
        )
    }
    fn size_hint(&self) -> hyper::body::SizeHint {
        hyper::body::SizeHint::with_exact(self.0)
    }
}

fn speedtest(query: Option<&str>) -> PeerResponse {
    let bytes = query
        .and_then(|q| url::form_urlencoded::parse(q.as_bytes()).find(|(k, _)| k == "bytes"))
        .and_then(|(_, v)| v.parse::<u64>().ok())
        .unwrap_or(0)
        .min(MAX_SPEED_BYTES);
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .body(SpeedTest(bytes).boxed_unsync())
        .expect("valid streaming response")
}

pub struct PeerListener {
    endpoints: Vec<SocketAddr>,
    stop: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
    service: Arc<PeerService>,
    capacity: Arc<Semaphore>,
}

impl PeerListener {
    pub async fn bind(
        addresses: &[SocketAddr],
        service: Arc<PeerService>,
        cancel: CancellationToken,
    ) -> io::Result<Self> {
        if addresses.is_empty()
            || addresses.len() > 32
            || addresses
                .iter()
                .any(|address| !lan::private_ip(address.ip()))
        {
            return Err(io::Error::other(
                "peer listener needs an explicit private interface",
            ));
        }
        let mut listeners = Vec::with_capacity(addresses.len());
        let mut endpoints = Vec::with_capacity(addresses.len());
        for address in addresses {
            let Some(listener) = bind_available_interface(*address).await? else {
                continue;
            };
            endpoints.push(listener.local_addr()?);
            listeners.push(listener);
        }
        if listeners.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "no advertised private peer interface is currently available",
            ));
        }
        let stop = cancel.child_token();
        let capacity = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let tasks = listeners
            .into_iter()
            .map(|listener| {
                serve_peer_listener(listener, stop.clone(), service.clone(), capacity.clone())
            })
            .collect();
        Ok(Self {
            endpoints,
            stop,
            tasks,
            service,
            capacity,
        })
    }

    /// Add newly available interfaces while existing tunnels retain their
    /// listener and authenticated connections.
    pub async fn add(&mut self, addresses: &[SocketAddr]) -> io::Result<()> {
        if addresses.len() > 32
            || addresses
                .iter()
                .any(|address| !valid_peer_address(*address))
        {
            return Err(io::Error::other("invalid additional peer interfaces"));
        }
        for address in addresses {
            if self.endpoints.contains(address) {
                continue;
            }
            if self.endpoints.len() >= 32 {
                return Err(io::Error::other("peer interface limit reached"));
            }
            let Some(listener) = bind_available_interface(*address).await? else {
                continue;
            };
            self.endpoints.push(listener.local_addr()?);
            self.tasks.push(serve_peer_listener(
                listener,
                self.stop.clone(),
                self.service.clone(),
                self.capacity.clone(),
            ));
        }
        Ok(())
    }

    pub fn endpoints(&self) -> &[SocketAddr] {
        &self.endpoints
    }

    pub async fn close(mut self) -> io::Result<()> {
        self.stop.cancel();
        for task in self.tasks.drain(..) {
            task.await.map_err(io::Error::other)?;
        }
        Ok(())
    }
}

async fn bind_available_interface(address: SocketAddr) -> io::Result<Option<TcpListener>> {
    match TcpListener::bind(address).await {
        Ok(listener) => Ok(Some(listener)),
        // Interface discovery is a snapshot. An adapter or its address can
        // disappear between enumeration and bind without affecting other NICs.
        Err(error) if error.kind() == io::ErrorKind::AddrNotAvailable => Ok(None),
        Err(error) => Err(error),
    }
}

fn serve_peer_listener(
    listener: TcpListener,
    stop: CancellationToken,
    service: Arc<PeerService>,
    capacity: Arc<Semaphore>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                _ = connections.join_next(), if !connections.is_empty() => {}
                accepted = listener.accept() => {
                    let Ok((socket, remote)) = accepted else {break;};
                    if !lan::private_ip(remote.ip()) {continue;}
                    let Ok(permit) = capacity.clone().try_acquire_owned() else {continue;};
                    let (service, stop) = (service.clone(), stop.clone());
                    connections.spawn(async move {
                        let _permit = permit;
                        tokio::select! {
                            biased;
                            _ = stop.cancelled() => {}
                            _ = peer_connection(socket, remote.ip(), service) => {}
                        }
                    });
                }
            }
        }
        connections.shutdown().await;
    })
}

impl Drop for PeerListener {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn select_protocol(socket: &TcpStream) -> io::Result<bool> {
    let mut prefix = [0; MAGIC.len()];
    loop {
        let n = socket.peek(&mut prefix).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "peer socket closed",
            ));
        }
        if !MAGIC.starts_with(&prefix[..n]) {
            return Ok(false);
        }
        if n == MAGIC.len() {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

async fn read_hello(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    for _ in 0..MAX_HELLO {
        let byte = stream.read_u8().await?;
        if byte == b'\n' {
            return Ok(line);
        }
        line.push(byte);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "peer hello exceeds wire limit",
    ))
}

async fn peer_connection(
    mut socket: TcpStream,
    remote: IpAddr,
    service: Arc<PeerService>,
) -> io::Result<()> {
    socket.set_nodelay(true)?;
    if !timeout(HANDSHAKE_TIMEOUT, select_protocol(&socket)).await?? {
        let local = socket.local_addr()?;
        let handler = service_fn(move |request| {
            let service = service.clone();
            async move { Ok::<_, Infallible>(service.route(request, remote, local).await) }
        });
        return http1::Builder::new()
            .max_headers(64)
            .max_buf_size(32 * 1024)
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_secs(20))
            .serve_connection(TokioIo::new(socket), handler)
            .await
            .map_err(io::Error::other);
    }
    let hello = timeout(HANDSHAKE_TIMEOUT, read_hello(&mut socket)).await??;
    let token = hello
        .strip_prefix(MAGIC)
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(str::trim);
    if token
        .and_then(|token| service.authorized(token, remote))
        .is_none()
    {
        return socket.write_all(b"ERR unauthorized\n").await;
    }
    let rpc = service
        .config
        .lock()
        .map_err(|_| io::Error::other("peer state unavailable"))?
        .rpc;
    let Some(target) = rpc.then(|| service.rpc_address()).flatten() else {
        return socket.write_all(b"ERR rpc-server is not running\n").await;
    };
    let mut upstream = match timeout(CONNECT_TIMEOUT, TcpStream::connect(target)).await {
        Ok(Ok(stream)) => stream,
        _ => return socket.write_all(b"ERR rpc-server unreachable\n").await,
    };
    upstream.set_nodelay(true)?;
    socket.write_all(b"OK\n").await?;
    copy_bidirectional(&mut socket, &mut upstream).await?;
    Ok(())
}

#[derive(Default)]
struct Counters {
    connections: AtomicU64,
    active: AtomicU64,
    up: AtomicU64,
    down: AtomicU64,
    last_error: Mutex<Option<&'static str>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelStats {
    pub connections: u64,
    pub active: u64,
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub last_error: Option<&'static str>,
}

pub struct TunnelClient {
    address: SocketAddr,
    counters: Arc<Counters>,
    stop: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl TunnelClient {
    pub async fn bind(
        remote: SocketAddr,
        token: String,
        cancel: CancellationToken,
    ) -> io::Result<Self> {
        if !lan::private_ip(remote.ip()) || remote.port() == 0 || !valid_token(&token) {
            return Err(io::Error::other("invalid registered RPC peer"));
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let counters = Arc::new(Counters::default());
        let stop = cancel.child_token();
        let counter = counters.clone();
        let cancelled = stop.clone();
        let token: Arc<str> = token.into();
        let task = tokio::spawn(async move {
            let capacity = Arc::new(Semaphore::new(32));
            let mut sockets = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => break,
                    _ = sockets.join_next(), if !sockets.is_empty() => {}
                    accepted = listener.accept() => {
                        let Ok((local, _)) = accepted else {break;};
                        let Ok(permit) = capacity.clone().try_acquire_owned() else {continue;};
                        let (token, stats) = (token.clone(), counter.clone());
                        sockets.spawn(async move {
                            let _permit = permit;
                            stats.connections.fetch_add(1, Ordering::Relaxed);
                            let _active = Active::new(&stats.active);
                            if let Err(reason) = tunnel(local, remote, &token, &stats).await {
                                *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
                            }
                        });
                    }
                }
            }
            sockets.shutdown().await;
        });
        Ok(Self {
            address,
            counters,
            stop,
            task: Some(task),
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn stats(&self) -> TunnelStats {
        let c = &self.counters;
        TunnelStats {
            connections: c.connections.load(Ordering::Relaxed),
            active: c.active.load(Ordering::Relaxed),
            bytes_up: c.up.load(Ordering::Relaxed),
            bytes_down: c.down.load(Ordering::Relaxed),
            last_error: *c.last_error.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

    pub async fn close(mut self) -> io::Result<()> {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            task.await.map_err(io::Error::other)?;
        }
        Ok(())
    }
}

impl Drop for TunnelClient {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

struct Active<'a>(&'a AtomicU64);
impl<'a> Active<'a> {
    fn new(count: &'a AtomicU64) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct WireMeter<'a> {
    socket: TcpStream,
    sent: &'a AtomicU64,
    received: &'a AtomicU64,
}

impl tokio::io::AsyncRead for WireMeter<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let before = buffer.filled().len();
        let result = Pin::new(&mut self.socket).poll_read(cx, buffer);
        self.received
            .fetch_add((buffer.filled().len() - before) as u64, Ordering::Relaxed);
        result
    }
}

impl tokio::io::AsyncWrite for WireMeter<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.socket).poll_write(cx, buffer);
        if let std::task::Poll::Ready(Ok(n)) = result {
            self.sent.fetch_add(n as u64, Ordering::Relaxed);
        }
        result
    }
    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

async fn tunnel(
    local: TcpStream,
    endpoint: SocketAddr,
    token: &str,
    stats: &Counters,
) -> Result<(), &'static str> {
    let mut remote = timeout(CONNECT_TIMEOUT, async {
        let mut socket = TcpStream::connect(endpoint)
            .await
            .map_err(|_| "peer connection unavailable")?;
        socket
            .set_nodelay(true)
            .map_err(|_| "peer connection unavailable")?;
        socket
            .write_all(format!("KVRPC1 {token}\n").as_bytes())
            .await
            .map_err(|_| "peer handshake failed")?;
        let reply = read_hello(&mut socket)
            .await
            .map_err(|_| "peer handshake failed")?;
        match reply.as_slice() {
            b"OK" => Ok(socket),
            b"ERR unauthorized" => Err("unauthorized"),
            b"ERR rpc-server is not running" => Err("rpc-server is not running"),
            b"ERR rpc-server unreachable" => Err("rpc-server unreachable"),
            _ => Err("peer handshake failed"),
        }
    })
    .await
    .map_err(|_| "peer handshake timeout")??;
    local
        .set_nodelay(true)
        .map_err(|_| "local RPC connection unavailable")?;
    copy_bidirectional(
        &mut WireMeter {
            socket: local,
            sent: &stats.down,
            received: &stats.up,
        },
        &mut remote,
    )
    .await
    .map_err(|_| "RPC stream interrupted")?;
    Ok(())
}
