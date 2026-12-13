//! Windows two-stage lab. Only the pinned, embedded sidecar can be dispatched.
//! No listener, shell, executable from a frame, or public registration.
use super::{host, preparation, windows_preflight};
use crate::ownership::{WorkerOwnership, recovery::windows};
use base64::{Engine, engine::general_purpose::STANDARD};
use kvalah_governor::{Governor, Phase};
use kvalah_platform::{OwnedProcess, windows_sensors::NvidiaGpu};
use kvalah_scheduler::Workload;
use kvalah_worker::ExecutionPermit;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const CODE: &str =
    include_str!("../../../../../../compute/python/kvalah_compute/physical_stage.py");
const LIMIT: usize = 2 << 20;
fn invalid() -> io::Error {
    io::Error::other("invalid lab stage")
}
fn frames(r: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(r);
        loop {
            let mut line = Vec::new();
            if reader
                .by_ref()
                .take((LIMIT + 1) as u64)
                .read_until(b'\n', &mut line)
                .is_err()
                || line.len() > LIMIT
                || !line.ends_with(b"\n")
                || tx.send(line).is_err()
            {
                break;
            }
        }
    });
    rx
}

struct Monitor {
    started: Instant,
    governor: Governor,
    device: NvidiaGpu,
}
impl Monitor {
    fn check(&mut self, initial: bool) -> io::Result<()> {
        let mut host = windows_preflight::host_sensors().map_err(|_| invalid())?;
        let gpu = self.device.sample()?;
        let policy = self.governor.policy();
        let spare = if initial { 3_u64 << 30 } else { 0 };
        if gpu.free_bytes < (policy.min_free_vram_gib * 1073741824.0).ceil() as u64 + spare
            || host.ram_available_bytes.unwrap_or_default() < policy.ram_reserve_bytes() + spare
        {
            return Err(io::Error::other("memory reserve"));
        }
        host.temperature_c = Some(f64::from(gpu.temperature_c));
        host.vram_total_bytes = Some(gpu.total_bytes);
        host.vram_used_bytes = Some(gpu.total_bytes - gpu.free_bytes);
        self.governor.set_sensors(host);
        let at = preparation::moment(self.started);
        let d = self.governor.decide(
            at,
            if initial {
                Phase::Preflight
            } else {
                Phase::Compute
            },
            true,
            None,
        );
        if !d.run || self.governor.budget_fault() {
            return Err(io::Error::other(format!("Governor {:?}", d.reason)));
        }
        Ok(())
    }
    fn receive(&mut self, rx: &Receiver<Vec<u8>>) -> io::Result<Vec<u8>> {
        let since = Instant::now();
        while since.elapsed() < Duration::from_secs(125)
            && self.started.elapsed() < Duration::from_secs(1500)
        {
            self.check(false)?;
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(data) => return Ok(data),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("peer disconnected"));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "stage deadline"))
    }

    fn drive(&mut self, child: &mut OwnedProcess, role: &str) -> io::Result<()> {
        let (mut input, output, errors) = child.take_pipes()?;
        std::thread::spawn(move || {
            let _ = io::copy(&mut errors.take(32768), &mut io::stderr());
        });
        let peer = frames(io::stdin());
        let messages = frames(output);
        let key = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
            .map_err(|_| invalid())?;
        let signer = Ed25519KeyPair::from_pkcs8(key.as_ref()).map_err(|_| invalid())?;
        let session = getrandom::u64().map_err(|_| invalid())?.to_string();
        let mut rest = Duration::ZERO;
        for seq in 0..=512u32 {
            if seq != 0 {
                let frame = self.receive(&peer)?;
                let req: Value = serde_json::from_slice(&frame)?;
                if req["seq"] != seq || req["session"] != session {
                    return Err(invalid());
                }
                if req["op"] == "close" {
                    return Ok(());
                }
                let until = Instant::now() + rest;
                while Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(60));
                    self.check(false)?;
                }
                self.check(false)?;
                input.write_all(&frame)?;
                input.flush()?;
            }
            let start = preparation::moment(self.started);
            let line = self.receive(&messages)?;
            let res: Value = serde_json::from_slice(&line)?;
            if res["seq"] != seq || res["role"] != role {
                return Err(invalid());
            }
            let at = preparation::moment(self.started);
            let wall = at.monotonic_ms.saturating_sub(start.monotonic_ms);
            let active = res["gpu_ms"].as_u64().ok_or_else(invalid)?.max(1);
            // The dispatch may finish before a zero-duration poll. Never discount the next wait.
            let charged = active.min(wall);
            self.governor.account(at, wall, charged, 0, 0, None);
            let delay = self
                .governor
                .after_step(charged, start.monotonic_ms, at)
                .map_err(|_| invalid())?;
            if !delay.is_finite() || self.governor.budget_fault() {
                return Err(invalid());
            }
            rest = Duration::from_millis(
                (delay.ceil() as u64).max(active.saturating_sub(charged) * 10),
            );
            let reading = self.device.sample()?;
            let receipt = serde_json::to_vec(&json!({"session":session,"payload":res,
                "temperature_c":reading.temperature_c,"free_bytes":reading.free_bytes,
                "wall_ms":wall,"rest_ms":rest.as_millis()}))?;
            let mut out = io::stdout().lock();
            writeln!(
                out,
                "{}",
                json!({"receipt":STANDARD.encode(&receipt),
                "signature":STANDARD.encode(signer.sign(&receipt).as_ref()),"key":STANDARD.encode(signer.public_key().as_ref())})
            )?;
            out.flush()?;
        }
        Err(invalid())
    }
}

pub(crate) fn stage(
    path: &Path,
    supervised: bool,
    args: Vec<std::ffi::OsString>,
) -> io::Result<()> {
    let [python, model, role, uuid] = args.as_slice() else {
        return Err(invalid());
    };
    if std::env::var_os("KVALAH_LAB_AUTHORITY_DIR").is_none() {
        return Err(invalid());
    }
    let role = role.to_str().ok_or_else(invalid)?;
    let workload = match role {
        "train" => Workload::Training,
        "prefix" | "suffix" | "reference" | "evaluate" => Workload::Evaluation,
        _ => return Err(invalid()),
    };
    if supervised {
        return if windows::physical(path, &args)? {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    let python = kvalah_platform::interpreter(Path::new(python))?;
    let model = Path::new(model);
    if !model.is_absolute() {
        return Err(invalid());
    }
    let owner = WorkerOwnership::with_source(path.to_path_buf(), Some("desktop".into()));
    let mut permit = Box::new(owner.take(workload)?);
    let mut monitor = Monitor {
        started: Instant::now(),
        governor: preparation::local_governor(
            path,
            host::platform_default_policy(),
            host::activity(),
            false,
        )
        .map_err(|_| invalid())?,
        device: NvidiaGpu::open(uuid.to_str().ok_or_else(invalid)?)?,
    };
    monitor.check(true)?;
    let mut cmd = Command::new(python);
    cmd.args(["-I", "-B", "-u", "-c", CODE, role])
        .arg(model)
        .arg(path)
        .env("HF_HUB_OFFLINE", "1")
        .env("TRANSFORMERS_OFFLINE", "1")
        .env("OMP_NUM_THREADS", "1")
        .env("MKL_NUM_THREADS", "1")
        .env("CUDA_VISIBLE_DEVICES", uuid)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    permit.before_dispatch()?;
    let mut child = OwnedProcess::spawn(cmd)?;
    let result = monitor.drive(&mut child, role);
    let wait = Instant::now();
    while child.try_wait()?.is_none() {
        if wait.elapsed() > Duration::from_secs(8) {
            return Err(io::Error::other("stage shutdown timed out"));
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    child.drain_after_exit(Duration::from_secs(4))?;
    monitor
        .governor
        .settle_local_elapsed(preparation::moment(monitor.started));
    preparation::save_ledger(path, &monitor.governor).map_err(|_| invalid())?;
    permit.quiesced()?;
    result
}
