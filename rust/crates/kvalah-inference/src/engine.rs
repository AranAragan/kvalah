//! Owns llama.cpp child trees and observes actual loopback engine readiness.
use crate::pool::PoolPlan;
use kvalah_platform::OwnedProcess;
use serde::Serialize;
use std::{
    collections::VecDeque,
    ffi::OsString,
    io::{self, Read},
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    process::{Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpStream, task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;

const LOG_CAPACITY: usize = 200;
const PLACEMENT_CAPACITY: usize = 256;
const LOG_LINE_BYTES: usize = 1000;
const HEALTH_TIMEOUT: Duration = Duration::from_secs(3);
pub const STALL_WARN: Duration = Duration::from_secs(180);
pub const STALL_STOP: Duration = Duration::from_secs(600);
const INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Log {
    sequence: u64,
    lines: VecDeque<String>,
    placements: VecDeque<String>,
}

fn drain(mut input: impl Read, buffer: &Mutex<Log>) -> io::Result<()> {
    let mut chunk = [0; 8192];
    let mut line = Vec::with_capacity(LOG_LINE_BYTES);
    loop {
        let n = input.read(&mut chunk)?;
        if n == 0 {
            if !line.is_empty() {
                publish(buffer, &line)?;
            }
            return Ok(());
        }
        for byte in &chunk[..n] {
            if *byte == b'\n' {
                publish(buffer, &line)?;
                line.clear();
            } else if line.len() < LOG_LINE_BYTES {
                line.push(*byte);
            }
        }
    }
}

fn publish(buffer: &Mutex<Log>, data: &[u8]) -> io::Result<()> {
    let text = String::from_utf8_lossy(data).trim().to_owned();
    if text.is_empty() {
        return Ok(());
    }
    let mut log = buffer
        .lock()
        .map_err(|_| io::Error::other("engine log unavailable"))?;
    log.sequence = log.sequence.saturating_add(1);
    if log.lines.len() == LOG_CAPACITY {
        log.lines.pop_front();
    }
    if text.contains("load_tensors: layer ") && text.contains("assigned to device ") {
        if log.placements.len() == PLACEMENT_CAPACITY {
            log.placements.pop_front();
        }
        log.placements.push_back(text.clone());
    }
    log.lines.push_back(text);
    Ok(())
}

#[derive(Clone, Copy)]
enum Role {
    Llama,
    Rpc,
}

#[derive(Clone, Copy, Default)]
pub struct EngineTuning {
    pub threads: Option<u16>,
    pub verbose: bool,
    pub disable_flash_attention: bool,
}

#[derive(Clone, Copy, Serialize)]
pub struct EngineReady {
    pub context: Option<u32>,
    pub stall_warning_seen: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineDevice {
    pub name: String,
    pub description: String,
    pub total_mi_b: Option<u64>,
    pub free_mi_b: Option<u64>,
}

impl EngineDevice {
    pub fn is_gpu(&self) -> bool {
        let name = self.name.to_ascii_uppercase();
        !["RPC", "CPU", "BLAS", "AMX", "ACCEL"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
    }

    pub fn integrated(&self) -> bool {
        let text = self.description.to_ascii_lowercase();
        if ["apple", "nvidia", "geforce", "rtx", "quadro", "tesla"]
            .iter()
            .any(|brand| text.contains(brand))
        {
            return false;
        }
        let intel = text.contains("intel")
            && ["uhd", "iris", "hd graphics", "graphics"]
                .iter()
                .any(|word| text.contains(word))
            && !text.contains("arc(tm) a");
        let radeon = text.contains("radeon")
            && (text.contains("graphics")
                || text.contains("vega")
                || text
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|word| {
                        word.strip_suffix('m').is_some_and(|model| {
                            model.len() == 3 && model.bytes().all(|b| b.is_ascii_digit())
                        })
                    }));
        intel || radeon || text.contains("vega")
    }
}

pub struct ManagedEngine {
    pid: u32,
    stop: CancellationToken,
    log: Arc<Mutex<Log>>,
    owner: Option<JoinHandle<io::Result<ExitStatus>>>,
    live: EngineLiveness,
}

#[derive(Clone)]
pub struct EngineLiveness(Arc<AtomicBool>);

impl EngineLiveness {
    pub fn active(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl ManagedEngine {
    /// List observed device buffers through an existing llama.cpp entry point.
    /// Endpoints must already be verified local tunnels.
    pub async fn list_devices(
        binary: &Path,
        rpc: &[SocketAddr],
        cancel: CancellationToken,
    ) -> io::Result<Vec<EngineDevice>> {
        if rpc.len() > 64
            || rpc
                .iter()
                .any(|addr| !addr.ip().is_loopback() || addr.port() == 0)
        {
            return Err(io::Error::other("invalid local RPC endpoints"));
        }
        let mut args = Vec::new();
        if !rpc.is_empty() {
            args.extend([
                "--rpc".into(),
                rpc.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            ]);
        }
        // llama.cpp enumerates devices immediately when it parses this flag.
        args.push("--list-devices".into());
        let process = Self::start(binary, Role::Llama, args, cancel.clone())?;
        let logs = process.log.clone();
        let observed = tokio::select! {
            biased;
            _=cancel.cancelled()=>Err(io::Error::new(io::ErrorKind::Interrupted,"device probe cancelled")),
            result=tokio::time::timeout(Duration::from_secs(20),async{
                while process.running(){tokio::time::sleep(Duration::from_millis(25)).await;}
            })=>result.map_err(io::Error::from),
        };
        let status = process.shutdown().await?;
        observed?;
        if !status.success() {
            return Err(io::Error::other("llama.cpp device discovery failed"));
        }
        let log = logs
            .lock()
            .map_err(|_| io::Error::other("engine log unavailable"))?;
        Ok(parse_devices(log.lines.iter().map(String::as_str)))
    }

    pub fn start_pool(
        binary: &Path,
        plan: PoolPlan,
        tuning: EngineTuning,
        stop: CancellationToken,
    ) -> io::Result<Self> {
        let mut args = plan
            .args()
            .map_err(|_| io::Error::other("invalid pool plan"))?;
        if let Some(threads) = tuning.threads {
            if threads == 0 {
                return Err(io::Error::other("invalid engine thread count"));
            }
            args.extend([
                "--threads".into(),
                threads.to_string(),
                "--threads-batch".into(),
                threads.to_string(),
            ]);
        }
        if tuning.verbose {
            args.push("--log-verbose".into());
        }
        if tuning.disable_flash_attention {
            args.extend(["--flash-attn".into(), "off".into()]);
        }
        Self::start(binary, Role::Llama, args, stop)
    }

    pub fn start_rpc(
        binary: &Path,
        port: u16,
        cache: bool,
        threads: Option<u16>,
        devices: &[String],
        stop: CancellationToken,
    ) -> io::Result<Self> {
        if port == 0
            || threads == Some(0)
            || devices.len() > 64
            || devices.iter().any(|device| !valid_device(device))
        {
            return Err(io::Error::other("invalid local RPC engine options"));
        }
        let mut args = vec![
            "--host".into(),
            Ipv4Addr::LOCALHOST.to_string(),
            "--port".into(),
            port.to_string(),
        ];
        if cache {
            args.push("--cache".into());
        }
        if let Some(threads) = threads {
            args.extend(["--threads".into(), threads.to_string()]);
        }
        if !devices.is_empty() {
            args.extend(["--device".into(), devices.join(",")]);
        }
        Self::start(binary, Role::Rpc, args, stop)
    }

    fn start(
        binary: &Path,
        role: Role,
        args: Vec<String>,
        stop: CancellationToken,
    ) -> io::Result<Self> {
        if stop.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "engine start cancelled",
            ));
        }
        let name = binary
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let stem = name.strip_suffix(".exe").unwrap_or(&name);
        let role_matches = match role {
            Role::Llama => stem == "llama-server",
            Role::Rpc => matches!(stem, "ggml-rpc-server" | "rpc-server"),
        };
        if !binary.is_absolute() || !role_matches || !binary.metadata()?.is_file() {
            return Err(io::Error::other(
                "expected a configured absolute engine executable",
            ));
        }
        let directory = binary
            .parent()
            .ok_or_else(|| io::Error::other("missing executable directory"))?;
        let mut command = Command::new(binary);
        command
            .args(args)
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if cfg!(target_os = "linux") {
            let old: OsString = std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
            let mut paths = vec![directory.to_owned()];
            paths.extend(std::env::split_paths(&old).filter(|p| !p.as_os_str().is_empty()));
            command.env(
                "LD_LIBRARY_PATH",
                std::env::join_paths(paths).map_err(io::Error::other)?,
            );
        }
        let mut process = OwnedProcess::spawn(command)?;
        let pid = process
            .id()
            .ok_or_else(|| io::Error::other("engine owner did not start"))?;
        let (stdin, stdout, stderr) = process.take_pipes()?;
        drop(stdin);
        let log = Arc::new(Mutex::new(Log::default()));
        let pipes = Arc::new(AtomicUsize::new(2));
        let output = {
            let (log, pipes) = (log.clone(), pipes.clone());
            std::thread::Builder::new()
                .name("kvalah-engine-stdout".into())
                .spawn(move || {
                    let _ = drain(stdout, &log);
                    pipes.fetch_sub(1, Ordering::Release);
                })?
        };
        let errors = {
            let (log, pipes) = (log.clone(), pipes.clone());
            std::thread::Builder::new()
                .name("kvalah-engine-stderr".into())
                .spawn(move || {
                    let _ = drain(stderr, &log);
                    pipes.fetch_sub(1, Ordering::Release);
                })?
        };
        let stop = stop.child_token();
        let cancelled = stop.clone();
        let live = EngineLiveness(Arc::new(AtomicBool::new(true)));
        let observed = live.clone();
        let owner = tokio::task::spawn_blocking(move || {
            while !cancelled.is_cancelled() && pipes.load(Ordering::Acquire) > 0 {
                std::thread::sleep(Duration::from_millis(25));
            }
            observed.0.store(false, Ordering::Release);
            let status = process.terminate()?;
            // Finishing engine output is required for deterministic diagnostics.
            output
                .join()
                .map_err(|_| io::Error::other("engine stdout reader failed"))?;
            errors
                .join()
                .map_err(|_| io::Error::other("engine stderr reader failed"))?;
            status.ok_or_else(|| io::Error::other("missing engine exit status"))
        });
        Ok(Self {
            pid,
            stop,
            log,
            owner: Some(owner),
            live,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn running(&self) -> bool {
        self.live.active()
    }

    pub fn liveness(&self) -> EngineLiveness {
        self.live.clone()
    }

    pub fn log(&self, limit: usize) -> Vec<String> {
        self.log.lock().map_or_else(
            |_| Vec::new(),
            |log| {
                log.lines
                    .iter()
                    .skip(log.lines.len().saturating_sub(limit))
                    .cloned()
                    .collect()
            },
        )
    }

    pub fn placements(&self) -> Vec<String> {
        self.log.lock().map_or_else(
            |_| Vec::new(),
            |log| log.placements.iter().cloned().collect(),
        )
    }

    pub async fn wait_rpc(&self, port: u16, limit: Duration) -> io::Result<()> {
        let started = Instant::now();
        let deadline = started + limit;
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let trace = std::env::var_os("KVALAH_RUST07_RPC_TRACE").is_some();
        loop {
            self.waiting()?;
            let attempt = tokio::select! {
                biased;
                _ = self.stop.cancelled() => return Err(io::Error::new(io::ErrorKind::Interrupted,"RPC startup cancelled")),
                attempt = tokio::time::timeout_at(deadline,TcpStream::connect(address)) => attempt,
            };
            if matches!(attempt, Ok(Ok(_))) {
                if trace {
                    eprintln!(
                        "{}",
                        serde_json::json!({"event":"rpc_worker_ready","elapsed_ms":started.elapsed().as_millis()})
                    );
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                if trace {
                    eprintln!(
                        "{}",
                        serde_json::json!({"event":"rpc_worker_deadline","elapsed_ms":started.elapsed().as_millis(),"engine_alive":self.running(),"tail":self.log(20)})
                    );
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "RPC startup timeout",
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    pub async fn wait_health(
        &self,
        port: u16,
        api_key: &str,
        traffic: impl Fn() -> u64,
    ) -> io::Result<EngineReady> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(HEALTH_TIMEOUT)
            .build()
            .map_err(io::Error::other)?;
        let base = format!("http://127.0.0.1:{port}");
        let mut last = None;
        let mut progress = Instant::now();
        let mut warned = false;
        let trace = std::env::var_os("KVALAH_RUST07_RPC_TRACE").is_some();
        let result = loop {
            self.waiting()?;
            let current = (
                self.log
                    .lock()
                    .map_err(|_| io::Error::other("engine log unavailable"))?
                    .sequence,
                traffic(),
            );
            if last != Some(current) {
                progress = Instant::now();
                last = Some(current);
                if trace {
                    let mut tail = self.log(5);
                    if !api_key.is_empty() {
                        for line in &mut tail {
                            *line = line.replace(api_key, "[redacted]");
                        }
                    }
                    eprintln!(
                        "{}",
                        serde_json::json!({"event":"rpc_startup","engine_lines":current.0,"tunnel_bytes":current.1,"tail":tail})
                    );
                }
            }
            let idle = progress.elapsed();
            warned |= idle > STALL_WARN;
            if idle > STALL_STOP {
                self.stop.cancel();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "engine load stalled",
                ));
            }
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => return Err(io::Error::new(io::ErrorKind::Interrupted,"engine startup cancelled")),
                response = client.get(format!("{base}/health")).send() => {
                    if response.is_ok_and(|reply|reply.status().is_success()) {break true;}
                }
            }
            tokio::time::sleep(INTERVAL).await;
        };
        debug_assert!(result);
        let context = self.context(&client, &base, api_key).await;
        Ok(EngineReady {
            context,
            stall_warning_seen: warned,
        })
    }

    async fn context(&self, client: &reqwest::Client, base: &str, key: &str) -> Option<u32> {
        let mut reply = client
            .get(format!("{base}/props"))
            .bearer_auth(key)
            .send()
            .await
            .ok()?;
        if !reply.status().is_success() {
            return None;
        }
        let mut body = Vec::new();
        while let Some(chunk) = reply.chunk().await.ok()? {
            if body.len() + chunk.len() > 256 * 1024 {
                return None;
            }
            body.extend(chunk);
        }
        let props: serde_json::Value = serde_json::from_slice(&body).ok()?;
        let context: u32 = props["default_generation_settings"]["n_ctx"]
            .as_u64()?
            .try_into()
            .ok()?;
        (context > 0).then_some(context)
    }

    fn waiting(&self) -> io::Result<()> {
        if self.stop.is_cancelled() {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "engine startup cancelled",
            ))
        } else if !self.running() {
            Err(io::Error::other("engine exited before readiness"))
        } else {
            Ok(())
        }
    }

    pub async fn shutdown(mut self) -> io::Result<ExitStatus> {
        self.stop.cancel();
        let status = self
            .owner
            .take()
            .ok_or_else(|| io::Error::other("engine already joined"))?
            .await
            .map_err(io::Error::other)??;
        if std::env::var_os("KVALAH_RUST07_RPC_TRACE").is_some() {
            eprintln!(
                "{}",
                serde_json::json!({"event":"engine_exit","status":status.to_string(),
                    "captured_lines":self.log.lock().map_or(0, |log|log.sequence)})
            );
        }
        Ok(status)
    }
}

fn parse_devices<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<EngineDevice> {
    let mut result = Vec::new();
    let mut found = false;
    for line in lines {
        if line.trim().eq_ignore_ascii_case("Available devices:") {
            found = true;
            continue;
        }
        let Some((name, description)) = line.trim().split_once(':') else {
            continue;
        };
        if !found || !valid_device(name) || description.trim().is_empty() {
            continue;
        }
        let mut description = description.trim();
        let mut total = None;
        let mut free = None;
        if let Some((prefix, suffix)) = description.rsplit_once('(')
            && let Some(raw) = suffix.strip_suffix(" MiB free)")
            && let Some((total_value, free_value)) = raw.split_once(" MiB, ")
            && let (Ok(t), Ok(f)) = (
                total_value.trim().parse::<u64>(),
                free_value.trim().parse::<u64>(),
            )
            && f <= t
        {
            description = prefix.trim_end();
            total = Some(t);
            free = Some(f);
        }
        result.push(EngineDevice {
            name: name.into(),
            description: description.into(),
            total_mi_b: total,
            free_mi_b: free,
        });
    }
    result
}

impl Drop for ManagedEngine {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn valid_device(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && name.len() <= 64
}
