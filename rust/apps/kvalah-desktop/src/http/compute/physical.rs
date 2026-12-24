//! Windows two-stage lab. Only the pinned, embedded sidecar can be dispatched.
//! Private pairs use a separate, mutually pinned coordinator connection.
mod adam;
#[cfg(all(feature = "memory-transfer-lab", any(windows, target_os = "macos")))]
mod coexist;
#[cfg(all(windows, feature = "memory-transfer-lab"))]
mod duty;
pub(crate) mod pair;
#[cfg(windows)]
use super::windows_preflight;
use super::{host, preparation};
#[cfg(all(windows, feature = "memory-transfer-lab"))]
use crate::memory_nvml::{self, Failure as SensorFailure};
use crate::ownership::WorkerOwnership;
#[cfg(windows)]
use crate::ownership::recovery::windows;
use base64::{Engine, engine::general_purpose::STANDARD};
use kvalah_governor::{Governor, Phase};
#[cfg(all(windows, feature = "memory-transfer-lab"))]
use kvalah_memory_lab::attempt_evidence::Phase as GpuPhase;
use kvalah_platform::OwnedProcess;
#[cfg(windows)]
use kvalah_platform::windows_sensors::{GpuSample, NvidiaGpu, nvml_status};
use kvalah_scheduler::Workload;
use kvalah_worker::ExecutionPermit;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const COHORT: &str = concat!(
    include_str!("../../../../../../compute/python/kvalah_compute/cohort_data.py"),
    "\n",
    include_str!("../../../../../../compute/python/kvalah_compute/cohort_ns.py"),
    "\n",
    include_str!("../../../../../../compute/python/kvalah_compute/cohort_stage.py")
);
const CODE: &str =
    include_str!("../../../../../../compute/python/kvalah_compute/physical_stage.py");
const LIMIT: usize = 2 << 20;
fn invalid() -> io::Error {
    io::Error::other("invalid lab stage")
}
fn frames(r: impl Read + Send + 'static, commands: bool) -> Receiver<Vec<u8>> {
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
            {
                break;
            }
            // The caller can keep its input pipe open until the supervisor exits.
            // Do not block a detached stdin reader on another frame after close.
            // The monitor still validates sequence and session on this last frame.
            let close = commands
                && serde_json::from_slice::<Value>(&line).is_ok_and(|msg| msg["op"] == "close");
            if tx.send(line).is_err() || close {
                break;
            }
        }
    });
    rx
}

#[cfg(windows)]
#[derive(Debug)]
struct MemoryReserve;

#[cfg(windows)]
impl std::fmt::Display for MemoryReserve {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("memory reserve")
    }
}

#[cfg(windows)]
impl std::error::Error for MemoryReserve {}

struct Monitor {
    one_shot: Option<Box<dyn Fn() -> io::Result<()>>>,
    paired_profile: bool,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    memory_guard: Option<Box<dyn Fn() -> io::Result<()>>>,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    memory_generation: Option<u64>,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    memory_deadline: Option<Instant>,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    last_gpu_sample: Option<Instant>,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    nvml: Option<memory_nvml::Client>,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    gpu_phase: GpuPhase,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    gpu_failures: u64,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    gpu_owner_acquired: bool,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    gpu_retry_spent: bool,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    campaign_diagnostics: Option<std::thread::JoinHandle<io::Result<Vec<u8>>>>,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    short_score: Option<kvalah_memory_lab::short_campaign::ScoreFrames>,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    duty: Option<duty::Duty>,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    ui_permit: Option<UiPermit>,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    ui_stop: Option<UiStop>,
    initial_dispatch: Option<u8>,
    started: Instant,
    governor: Governor,
    #[cfg(all(feature = "memory-transfer-lab", any(windows, target_os = "macos")))]
    coexist: Option<coexist::Runtime>,
    #[cfg(windows)]
    uuid: String,
    #[cfg(windows)]
    device: Option<NvidiaGpu>,
    revoked: Option<std::path::PathBuf>,
}

#[cfg(all(windows, feature = "memory-transfer-lab"))]
type UiPermit = Box<dyn FnMut(u32, &str, &dyn Fn() -> io::Result<()>) -> io::Result<()>>;
#[cfg(all(windows, feature = "memory-transfer-lab"))]
type UiStop = Box<dyn FnOnce(&str, &dyn Fn() -> io::Result<()>) -> io::Result<()>>;
#[cfg(windows)]
const GPU_SENSOR_WINDOW: Duration = Duration::from_secs(2);

#[cfg(windows)]
#[derive(Debug)]
struct GpuObservationDeadline {
    elapsed: Duration,
    detail: String,
}

#[cfg(windows)]
impl std::fmt::Display for GpuObservationDeadline {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "GPU telemetry deadline after {} ms ({})",
            self.elapsed.as_millis(),
            self.detail
        )
    }
}

#[cfg(windows)]
impl std::error::Error for GpuObservationDeadline {}

#[cfg(windows)]
fn gpu_observation_deadline(elapsed: Duration, detail: String) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        GpuObservationDeadline { elapsed, detail },
    )
}

fn campaign_frame(seq: u32, rows: u32, session: &str) -> io::Result<Vec<u8>> {
    let terminal = rows.checked_add(2).ok_or_else(invalid)?;
    let op = match seq {
        1.. if seq < terminal => "next",
        _ if seq == terminal => "close",
        _ => return Err(invalid()),
    };
    let mut message = serde_json::to_vec(&json!({"op":op,"seq":seq,"session":session}))?;
    message.push(b'\n');
    Ok(message)
}

impl Monitor {
    fn new(path: &Path, _uuid: &str, enrolled: bool) -> io::Result<Self> {
        Ok(Self {
            started: Instant::now(),
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            memory_guard: None,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            memory_generation: None,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            memory_deadline: None,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            last_gpu_sample: None,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            nvml: None,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            gpu_phase: GpuPhase::GpuObservation,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            gpu_failures: 0,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            gpu_owner_acquired: false,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            gpu_retry_spent: false,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            campaign_diagnostics: None,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            short_score: None,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            duty: None,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            ui_permit: None,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            ui_stop: None,
            initial_dispatch: None,
            #[cfg(all(feature = "memory-transfer-lab", any(windows, target_os = "macos")))]
            coexist: None,
            governor: preparation::local_governor(
                path,
                if enrolled {
                    crate::ownership::limits::policy(path, host::platform_default_policy())?
                } else {
                    host::platform_default_policy()
                },
                host::activity(),
                false,
            )
            .map_err(|_| invalid())?,
            #[cfg(windows)]
            uuid: _uuid.to_owned(),
            #[cfg(windows)]
            device: None,
            one_shot: None,
            paired_profile: false,
            revoked: enrolled.then(|| path.join("revoked")),
        })
    }
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    fn observe_memory_gpu(&mut self) -> Result<GpuSample, (GpuPhase, SensorFailure)> {
        let guard = self
            .memory_guard
            .as_deref()
            .expect("memory scope installed");
        let expires = self.memory_deadline.expect("memory deadline installed");
        let generation = self.memory_generation.expect("memory generation installed");
        if self.nvml.is_none() {
            let client =
                memory_nvml::Client::start(&self.uuid, generation, self.started, expires, guard)
                    .map_err(|error| (GpuPhase::GpuPreparation, error))?;
            self.nvml = Some(client);
        }
        let start = Instant::now();
        let deadline = expires.min(start + memory_nvml::SAMPLE_WINDOW);
        let sample = self
            .nvml
            .as_mut()
            .expect("sensor prepared")
            .sample(deadline, guard)
            .map_err(|error| (self.gpu_phase, error))?;
        self.last_gpu_sample = Some(start);
        Ok(sample)
    }

    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    fn record_gpu_failure(&mut self, phase: GpuPhase, error: &SensorFailure, terminal: bool) {
        eprintln!(
            "{}",
            json!({
                "event": if terminal {"mt013-failure"} else {"mt013-nvml-retry"},
                "phase": phase,
                "code": error.code(),
                "generation": self.memory_generation.map(|value| value.to_string()),
                "role": "msi",
                "pid": std::process::id(),
                "sequence": self.gpu_failures,
                "mono_ns": self.started.elapsed().as_nanos().to_string(),
                "last_sample_age_ms": self.last_gpu_sample.map(|time| time.elapsed().as_millis()),
            }),
        );
        self.gpu_failures += 1;
    }

    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    fn abort_memory_gpu(&mut self) -> Result<(), SensorFailure> {
        if let Some(mut sensor) = self.nvml.take() {
            sensor.abort()?;
        }
        Ok(())
    }

    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    fn finish_memory_gpu(&mut self) -> io::Result<()> {
        if let Some(mut sensor) = self.nvml.take()
            && let Err(error) = sensor.finish(
                self.memory_deadline.expect("memory deadline installed"),
                self.memory_guard
                    .as_deref()
                    .expect("memory scope installed"),
            )
        {
            self.record_gpu_failure(GpuPhase::Release, &error, true);
            return Err(error.into());
        }
        Ok(())
    }

    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    fn finish_campaign_diagnostics(&mut self) -> io::Result<Vec<u8>> {
        self.campaign_diagnostics
            .take()
            .map(|capture| {
                capture
                    .join()
                    .map_err(|_| io::Error::other("CUDA diagnostic capture failed"))?
            })
            .transpose()
            .map(Option::unwrap_or_default)
    }

    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    fn recent_memory_gpu(&self) -> io::Result<()> {
        self.memory_guard.as_deref().ok_or_else(invalid)?()?;
        if self
            .last_gpu_sample
            .is_some_and(|at| at.elapsed() < memory_nvml::SAMPLE_WINDOW)
        {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "GPU sensor expired before ownership transition",
        ))
    }

    #[cfg(windows)]
    fn sample(&mut self) -> io::Result<GpuSample> {
        #[cfg(feature = "memory-transfer-lab")]
        if self.memory_guard.is_some() {
            let mut observed = self.observe_memory_gpu();
            if let Err((phase, error)) = &observed
                && !self.gpu_owner_acquired
                && !self.gpu_retry_spent
                && error.retryable()
                && self.memory_deadline.is_some_and(|expires| {
                    expires.saturating_duration_since(Instant::now()) >= memory_nvml::SAMPLE_WINDOW
                })
            {
                self.gpu_retry_spent = true;
                match self.abort_memory_gpu() {
                    Ok(()) => {
                        self.record_gpu_failure(*phase, error, false);
                        observed = self.observe_memory_gpu();
                    }
                    Err(cleanup) => {
                        self.record_gpu_failure(*phase, error, true);
                        self.record_gpu_failure(GpuPhase::Release, &cleanup, true);
                        return Err(cleanup.into());
                    }
                }
            }
            return match observed {
                Ok(sample) => Ok(sample),
                Err((phase, error)) => {
                    self.record_gpu_failure(phase, &error, true);
                    if let Err(cleanup) = self.abort_memory_gpu() {
                        self.record_gpu_failure(GpuPhase::Release, &cleanup, true);
                        return Err(cleanup.into());
                    }
                    Err(error.into())
                }
            };
        }

        // Non-laboratory and older single-stage callers retain the ordinary
        // in-process sample behavior and its original freshness limit.
        let start = Instant::now();
        for attempt in 0..=2 {
            let (action, reading) = if let Some(device) = self.device.as_ref() {
                ("sample", device.sample())
            } else {
                (
                    "open",
                    NvidiaGpu::open(&self.uuid).and_then(|device| {
                        let reading = device.sample()?;
                        self.device = Some(device);
                        Ok(reading)
                    }),
                )
            };
            let elapsed = start.elapsed();
            if elapsed > GPU_SENSOR_WINDOW {
                let detail = match reading {
                    Ok(_) => format!("{action} completed late"),
                    Err(error)
                        if error.kind() == io::ErrorKind::TimedOut
                            || nvml_status(&error) == Some(999) =>
                    {
                        format!("{action}: {error}")
                    }
                    Err(error) => return Err(error),
                };
                return Err(gpu_observation_deadline(elapsed, detail));
            }
            match reading {
                Ok(sample) => return Ok(sample),
                Err(error)
                    if nvml_status(&error) == Some(999)
                        && attempt < 2
                        && elapsed < Duration::from_millis(180) =>
                {
                    self.device = None;
                    eprintln!(
                        "physical stage retrying GPU telemetry after {} ms ({action}: {error})",
                        elapsed.as_millis()
                    );
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    return Err(gpu_observation_deadline(
                        elapsed,
                        format!("{action}: {error}"),
                    ));
                }
                Err(error) => return Err(error),
            }
        }
        Err(invalid())
    }
    #[cfg(all(feature = "memory-transfer-lab", any(windows, target_os = "macos")))]
    fn cache_gate(&mut self, role: crate::ownership::lab::LabRole) -> io::Result<()> {
        #[cfg(windows)]
        let sensors = {
            // Retain thermal observations previously supplied by NVML. A storage
            // transfer makes no allocation in the CUDA memory pool.
            let gpu = self.sample()?;
            let mut sensors = windows_preflight::host_sensors().map_err(|_| invalid())?;
            sensors.temperature_c = Some(f64::from(gpu.temperature_c));
            sensors
        };
        #[cfg(target_os = "macos")]
        let sensors = super::mlx_preflight::Memory::sample()
            .and_then(|s| s.for_stage(self.governor.policy(), false))
            .map_err(|_| io::Error::other("unified memory reserve or pressure"))?;
        self.governor.set_sensors(sensors);
        let at = preparation::moment(self.started);
        let decision = if let Some(runtime) = self.coexist.as_mut() {
            runtime.observe(None, self.governor.policy(), false)?;
            if !runtime.cpu_available() {
                return Err(io::Error::other("MT01 storage CPU capacity exhausted"));
            }
            runtime.gate(role, true, at, &mut self.governor)?
        } else {
            self.governor.local_lab_transfer_decision(at, 4 << 20)
        };
        if !decision.run || self.governor.budget_fault() {
            return Err(io::Error::other(format!("Governor {:?}", decision.reason)));
        }
        Ok(())
    }

    fn check(&mut self, initial: bool) -> io::Result<()> {
        if !self.ready(initial)? {
            return Err(io::Error::other("Governor UserActive"));
        }
        Ok(())
    }
    fn ready(&mut self, initial: bool) -> io::Result<bool> {
        if let Some(poll) = &self.one_shot {
            poll()?;
        }
        #[cfg(all(windows, feature = "memory-transfer-lab"))]
        if let Some(guard) = &self.memory_guard {
            guard()?;
        }
        if let Some(flag) = &self.revoked {
            if self.paired_profile {
                pair::enabled(flag.parent().ok_or_else(invalid)?)?;
            } else if flag.try_exists()? {
                return Err(io::Error::other("session cancelled"));
            }
        }
        #[cfg(windows)]
        let (host, _device_busy) = {
            let gpu = self.sample()?;
            let mut host = windows_preflight::host_sensors().map_err(|_| invalid())?;
            let policy = self.governor.policy();
            let spare = if initial { 3_u64 << 30 } else { 0 };
            if gpu.free_bytes < (policy.min_free_vram_gib * 1073741824.0).ceil() as u64 + spare
                || host.ram_available_bytes.unwrap_or_default() < policy.ram_reserve_bytes() + spare
            {
                return Err(io::Error::other(MemoryReserve));
            }
            host.temperature_c = Some(f64::from(gpu.temperature_c));
            host.vram_total_bytes = Some(gpu.total_bytes);
            host.vram_used_bytes = Some(gpu.total_bytes - gpu.free_bytes);
            (host, gpu.utilization_pct)
        };
        #[cfg(not(windows))]
        let host = super::mlx_preflight::Memory::sample()
            .and_then(|s| s.for_stage(self.governor.policy(), initial))
            .map_err(|_| io::Error::other("unified memory reserve or pressure"))?;
        #[cfg(all(windows, feature = "memory-transfer-lab"))]
        let real_idle = host.idle_s.is_some_and(|value| {
            value.is_finite() && value >= self.governor.policy().idle_minutes * 60.0
        });
        self.governor.set_sensors(host);
        let at = preparation::moment(self.started);
        let phase = if initial {
            Phase::Preflight
        } else {
            Phase::Compute
        };
        #[cfg(all(windows, feature = "memory-transfer-lab"))]
        let active = self.coexist.as_mut();
        #[cfg(all(windows, feature = "memory-transfer-lab"))]
        let decision = if let Some(runtime) = active {
            use crate::ownership::lab::LabRole;
            let role = if initial {
                LabRole::Preflight
            } else {
                LabRole::Score
            };
            runtime.observe(Some(_device_busy), self.governor.policy(), real_idle)?;
            runtime.gate(role, false, at, &mut self.governor)?
        } else {
            self.governor.decide(at, phase, true, None)
        };
        #[cfg(not(all(windows, feature = "memory-transfer-lab")))]
        let decision = self.governor.decide(at, phase, true, None);
        if !self.governor.budget_fault()
            && matches!(decision.reason, Some(kvalah_governor::Reason::UserActive))
        {
            return Ok(false);
        }
        if !decision.run || self.governor.budget_fault() {
            return Err(io::Error::other(format!("Governor {:?}", decision.reason)));
        }
        Ok(true)
    }

    fn next_share(&mut self, initial: bool) -> io::Result<u8> {
        #[cfg(all(windows, feature = "memory-transfer-lab"))]
        {
            self.next_share_with_wait(initial, || Ok(()))
        }
        #[cfg(not(all(windows, feature = "memory-transfer-lab")))]
        {
            let _ = initial;
            Ok(self.governor.policy().gpu_target_pct)
        }
    }

    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    fn next_share_with_wait(
        &mut self,
        initial: bool,
        on_wait: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<u8> {
        if self.coexist.is_some() {
            let wait = Instant::now();
            let mut on_wait = Some(on_wait);
            loop {
                self.check(initial)?;
                if let Some(cap) = self.coexist.as_ref().and_then(coexist::Runtime::gpu_share) {
                    return Ok(cap);
                }
                if initial
                    && self.memory_guard.is_some()
                    && let Some(on_wait) = on_wait.take()
                {
                    on_wait()?;
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "state": "waiting-governor",
                            "elapsed_ms": self.started.elapsed().as_millis(),
                        })
                    );
                }
                if wait.elapsed() >= Duration::from_secs(30)
                    || self.started.elapsed() >= Duration::from_secs(1500)
                {
                    return Err(io::Error::other(
                        "MT01 load leaves no additional GPU capacity",
                    ));
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        }
        Ok(self.governor.policy().gpu_target_pct)
    }

    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    fn current_duty_share(&self) -> u8 {
        self.coexist
            .as_ref()
            .map_or(self.governor.policy().gpu_target_pct, |runtime| {
                runtime.gpu_share().unwrap_or(0)
            })
    }

    fn observe_duty(&mut self) -> io::Result<()> {
        #[cfg(all(windows, feature = "memory-transfer-lab"))]
        {
            let at = preparation::moment(self.started).monotonic_ms;
            let share = self.current_duty_share();
            if let Some(duty) = &mut self.duty {
                duty.observe(at, share)?;
            }
        }
        Ok(())
    }

    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    fn wait_duty(&mut self, initial: bool) -> io::Result<()> {
        let settled = (|| {
            while self.duty.as_ref().is_some_and(|duty| duty.remaining() > 0) {
                self.check(initial)?;
                self.observe_duty()?;
                if self.started.elapsed() >= Duration::from_secs(1500) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "MT01 duty deadline",
                    ));
                }
                if let Some(wait) = self.duty.as_ref().and_then(duty::Duty::wait_for_sample) {
                    std::thread::sleep(wait);
                }
            }
            Ok(())
        })();
        if let Err(cause) = settled {
            // A finite window can end before a crash reservation is paid.
            // Retain only the credit already observed before permission ended.
            if let Some(duty) = &self.duty
                && let Err(checkpoint) = duty.checkpoint()
            {
                return Err(io::Error::other(format!(
                    "{cause}. Duty checkpoint: {checkpoint}"
                )));
            }
            return Err(cause);
        }
        Ok(())
    }

    fn receive(&mut self, rx: &Receiver<Vec<u8>>) -> io::Result<Vec<u8>> {
        self.receive_by(rx, Instant::now(), 125)
    }
    fn receive_by(
        &mut self,
        rx: &Receiver<Vec<u8>>,
        since: Instant,
        seconds: u64,
    ) -> io::Result<Vec<u8>> {
        while since.elapsed() < Duration::from_secs(seconds)
            && self.started.elapsed() < Duration::from_secs(1500)
        {
            self.check(false)?;
            self.observe_duty()?;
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

    fn drive(
        &mut self,
        child: &mut OwnedProcess,
        role: &str,
        native: bool,
        queue: bool,
        campaign_rows: Option<u32>,
    ) -> io::Result<()> {
        let (mut input, output, errors) = child.take_pipes()?;
        #[cfg(all(windows, feature = "memory-transfer-lab"))]
        let keep_diagnostics = self.short_score.is_some();
        #[cfg(not(all(windows, feature = "memory-transfer-lab")))]
        let keep_diagnostics = false;
        let diagnostics = std::thread::spawn(move || {
            const LIMIT: usize = 32768;
            if !keep_diagnostics {
                io::copy(&mut errors.take(LIMIT as u64), &mut io::stderr())?;
                return Ok(Vec::new());
            }
            let mut captured = Vec::new();
            let mut stream = errors.take(LIMIT as u64 + 1);
            let mut chunk = [0; 4096];
            loop {
                let read = stream.read(&mut chunk)?;
                if read == 0 {
                    break;
                }
                let bytes = &chunk[..read];
                io::stderr().write_all(bytes)?;
                captured.extend_from_slice(bytes);
            }
            if captured.len() > LIMIT {
                return Err(io::Error::other(
                    "CUDA diagnostics exceed the capture limit",
                ));
            }
            Ok(captured)
        });
        #[cfg(all(windows, feature = "memory-transfer-lab"))]
        if keep_diagnostics {
            self.campaign_diagnostics = Some(diagnostics);
        }
        #[cfg(not(all(windows, feature = "memory-transfer-lab")))]
        drop(diagnostics);
        let messages = frames(output, false);
        self.drive_frames(role, native, queue, campaign_rows, &mut input, &messages)
    }

    fn drive_frames(
        &mut self,
        role: &str,
        native: bool,
        queue: bool,
        campaign_rows: Option<u32>,
        input: &mut impl Write,
        messages: &Receiver<Vec<u8>>,
    ) -> io::Result<()> {
        let peer = campaign_rows.is_none().then(|| frames(io::stdin(), true));
        let key = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
            .map_err(|_| invalid())?;
        let signer = Ed25519KeyPair::from_pkcs8(key.as_ref()).map_err(|_| invalid())?;
        let session = getrandom::u64().map_err(|_| invalid())?.to_string();
        let mut allowed = Instant::now();
        let mut dispatch_target = match self.initial_dispatch.take() {
            Some(target) => target,
            None => self.next_share(true)?,
        };
        for seq in 0..=512u32 {
            let queued = self.started.elapsed().as_micros();
            let mut arrived = queued;
            let mut exchange = None;
            let mut dispatched = Instant::now();
            if seq != 0 {
                let frame = if let Some(peer) = &peer {
                    self.receive(peer)?
                } else {
                    #[cfg(all(windows, feature = "memory-transfer-lab"))]
                    self.memory_guard.as_deref().ok_or_else(invalid)?()?;
                    campaign_frame(seq, campaign_rows.ok_or_else(invalid)?, &session)?
                };
                arrived = self.started.elapsed().as_micros();
                dispatched = Instant::now();
                let req: Value = serde_json::from_slice(&frame)?;
                if req["seq"] != seq || req["session"] != session {
                    return Err(invalid());
                }
                if req["op"] == "close" {
                    #[cfg(all(windows, feature = "memory-transfer-lab"))]
                    if let Some(score) = &mut self.short_score {
                        score.close(seq, &session)?;
                    }
                    #[cfg(all(windows, feature = "memory-transfer-lab"))]
                    if let Some(duty) = &self.duty {
                        duty.checkpoint()?;
                    }
                    return Ok(());
                }
                #[cfg(all(windows, feature = "memory-transfer-lab"))]
                if self.short_score.is_some() && req["op"] != "next" {
                    return Err(invalid());
                }
                // Settle already completed frame gaps once, including required idle time.
                self.governor
                    .settle_local_elapsed(preparation::moment(self.started));
                #[cfg(all(windows, feature = "memory-transfer-lab"))]
                self.wait_duty(false)?;
                while Instant::now() < allowed {
                    if queue && dispatched.elapsed() >= Duration::from_secs(20) {
                        return Err(io::Error::other("queue dispatch expired"));
                    }
                    std::thread::sleep(Duration::from_millis(60));
                    self.check(false)?;
                }
                self.governor
                    .settle_local_elapsed(preparation::moment(self.started));
                self.check(false)?;
                if native {
                    exchange = Some(adam::Exchange::begin(&req, seq)?);
                }
                dispatch_target = self.next_share(false)?;
                #[cfg(all(windows, feature = "memory-transfer-lab"))]
                if let Some(permit) = &mut self.ui_permit {
                    permit(
                        seq,
                        &session,
                        self.memory_guard.as_deref().ok_or_else(invalid)?,
                    )?;
                    self.recent_memory_gpu()?;
                }
                #[cfg(all(windows, feature = "memory-transfer-lab"))]
                if let Some(duty) = &mut self.duty {
                    duty.reserve(seq)?;
                }
                input.write_all(&frame)?;
                input.flush()?;
            }
            let released = self.started.elapsed().as_micros();
            let start = preparation::moment(self.started);
            let mut private = Vec::new();
            let res: Value = if let Some(x) = exchange {
                let (mut value, steps, local) = x.run(self, messages, input)?;
                private = local;
                value["result"]["engine"] = steps;
                value
            } else if queue && seq > 0 {
                serde_json::from_slice(&self.receive_by(messages, dispatched, 20)?)?
            } else {
                serde_json::from_slice(&self.receive(messages)?)?
            };
            if res["seq"] != seq || res["role"] != role {
                return Err(invalid());
            }
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            if let Some(score) = &mut self.short_score {
                score.observe(seq, &session, &res["data"])?;
            }
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            if seq == 0
                && let Some(stop) = self.ui_stop.take()
            {
                stop(&session, self.memory_guard.as_deref().ok_or_else(invalid)?)?;
            }
            let received = self.started.elapsed().as_micros();
            let at = preparation::moment(self.started);
            let wall = at.monotonic_ms.saturating_sub(start.monotonic_ms);
            let active = res["active_ms"].as_u64().ok_or_else(invalid)?.max(1);
            // The dispatch may finish before a zero-duration poll. Never discount the next wait.
            let charged = active.min(wall);
            self.governor.account(at, wall, charged, 0, 0, None);
            let delay = self
                .governor
                .after_step_with_cap(charged, start.monotonic_ms, at, dispatch_target)
                .map_err(|_| invalid())?;
            if !delay.is_finite() || self.governor.budget_fault() {
                return Err(invalid());
            }
            let target = u64::from(dispatch_target);
            if target == 0 {
                return Err(invalid());
            }
            let extra = active
                .saturating_sub(charged)
                .saturating_mul(100)
                .div_ceil(target);
            let rest = Duration::from_millis((delay.ceil() as u64).max(extra));
            if rest > Duration::from_secs(1500) {
                return Err(io::Error::other("rest exceeds physical session"));
            }
            // Legacy scopes use the fixed wait after each step.
            allowed = Instant::now() + rest;
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            let rest = if let Some(duty) = &mut self.duty {
                let units = (delay.ceil() as u64)
                    .checked_mul(target)
                    .and_then(|amount| {
                        amount.checked_add(active.saturating_sub(charged).checked_mul(100)?)
                    })
                    .ok_or_else(invalid)?;
                duty.complete(seq, units)?;
                // Actual payment is based on new samples during permitted idle intervals.
                allowed = Instant::now();
                Duration::from_millis(units.div_ceil(target))
            } else {
                rest
            };
            let remaining = self.governor.remaining_wall_ms();
            let policy = self.governor.policy();
            let gpu_floor = if cfg!(windows) {
                (policy.min_free_vram_gib * 1073741824.).ceil() as u64
            } else {
                policy.ram_reserve_bytes()
            };
            let budget = json!({"wall_ms":remaining,"ram_floor":policy.ram_reserve_bytes(),
                "memory_floor":gpu_floor,"gpu_target_pct":policy.gpu_target_pct,
                "daily_hours":policy.daily_hours,"cpu_target_pct":policy.cpu_target_pct,
                "revision":policy.revision,"dispatch_gpu_pct":dispatch_target});
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            let budget = if let Some(duty) = &self.duty {
                let mut value = budget;
                value["duty_debt_percent_ms"] = json!(duty.remaining());
                value
            } else {
                budget
            };
            #[cfg(windows)]
            let reading = self.sample()?;
            #[cfg(windows)]
            let receipt = serde_json::to_vec(&json!({"session":session,"payload":res,
                "temperature_c":reading.temperature_c,"free_bytes":reading.free_bytes,
                "utilization_pct":reading.utilization_pct,"ram_available":windows_preflight::host_sensors().map_err(|_|invalid())?.ram_available_bytes,
                "budget":budget,"stage_us":[queued,arrived,released,received],"wall_ms":wall,"rest_ms":rest.as_millis()}))?;
            #[cfg(not(windows))]
            let receipt = {
                let hw = super::mlx_preflight::Memory::sample()
                    .and_then(|s| s.for_stage(self.governor.policy(), false))
                    .map_err(|_| invalid())?;
                if hw.thermal_severe {
                    return Err(io::Error::other("Governor ThermalState"));
                }
                serde_json::to_vec(&json!({"session":session,"payload":res,"unified":true,
                "thermal_state":"nominal",
                "free_bytes":hw.ram_available_bytes,"ram_available":hw.ram_available_bytes,
                "budget":budget,"stage_us":[queued,arrived,released,received],"wall_ms":wall,"rest_ms":rest.as_millis()}))?
            };
            let mut out = io::stdout().lock();
            let mut envelope = json!({"receipt":STANDARD.encode(&receipt),
                "signature":STANDARD.encode(signer.sign(&receipt).as_ref()),"key":STANDARD.encode(signer.public_key().as_ref())});
            if !private.is_empty() {
                envelope["local_steps"] = json!(private);
            }
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            if let Some(score) = &mut self.short_score {
                score.signed_frame(envelope.clone());
            }
            writeln!(out, "{envelope}")?;
            out.flush()?;
        }
        Err(invalid())
    }
}

#[cfg(all(windows, debug_assertions))]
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
    if supervised {
        return if windows::physical(path, &args)? {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    run_stage(
        path,
        Path::new(python),
        Path::new(model),
        role,
        uuid.to_str().ok_or_else(invalid)?,
        &[],
    )
}
fn run_stage(
    path: &Path,
    python: &Path,
    model: &Path,
    role: &str,
    uuid: &str,
    plan: &[String],
) -> io::Result<()> {
    let workload = match role {
        "train" => Workload::Training,
        "prefix" | "suffix" | "reference" | "evaluate" => Workload::Evaluation,
        _ => return Err(invalid()),
    };
    let python = kvalah_platform::interpreter(python)?;
    if !model.is_absolute() {
        return Err(invalid());
    }
    let owner = WorkerOwnership::with_source(path.to_path_buf(), Some("desktop".into()));
    let mut permit = Box::new(owner.take(workload)?);
    let mut monitor = Monitor::new(path, uuid, !plan.is_empty())?;
    monitor.paired_profile = !plan.is_empty();
    monitor.check(true)?;
    #[cfg(windows)]
    if plan.first().is_some_and(|p| p == "ministral") {
        let split = plan[1].parse::<u64>().map_err(|_| invalid())?;
        if !(1..26).contains(&split) {
            return Err(invalid());
        }
        let layers = if role == "prefix" { split } else { 26 - split };
        let floor = (monitor.governor.policy().min_free_vram_gib * 1073741824.0).ceil() as u64;
        let required = 805306368 + 6144 + layers * (232796160 + 4096 * 256) + (768 << 20);
        if monitor.sample()?.free_bytes < floor + required {
            return Err(io::Error::other("placement budget changed"));
        }
    }
    let subset = plan
        .first()
        .and_then(|p| kvalah_coordinator::paired::engine01::tail::fingerprint(p));
    let prefix = plan.first().is_some_and(|p| {
        matches!(
            p.as_str(),
            "engine02-prefix"
                | "engine02-prefix-1"
                | "engine02-next"
                | "engine02-next-1"
                | "engine02-third"
                | "engine02-third-1"
                | "engine02-msi"
        )
    });
    if prefix && !cfg!(feature = "lab-engine") {
        return Err(invalid());
    }
    let export = plan.first().is_some_and(|p| p == "engine01-export");
    let native = subset.is_some()
        || export
        || plan
            .first()
            .is_some_and(|v| matches!(v.as_str(), "engine01-r2" | "engine01-r3"));
    let queue = plan.first().is_some_and(|x| x == "queue01");
    let engine = prefix || queue || native || plan.first().is_some_and(|v| v == "engine01-r1");
    if engine {
        use kvalah_coordinator::paired::engine01::Plan;
        #[cfg(windows)]
        {
            let reserve =
                (monitor.governor.policy().min_free_vram_gib * 1073741824.0).ceil() as u64;
            if !Plan::fits(monitor.sample()?.free_bytes, reserve) {
                return Err(io::Error::other("engine placement budget changed"));
            }
        }
        #[cfg(target_os = "macos")]
        super::mlx_preflight::Memory::sample()
            .and_then(|m| m.suffix_budget(monitor.governor.policy(), Plan::REQUIRED))
            .map_err(|_| io::Error::other("engine unified memory budget changed"))?;
    }
    let mut cmd = Command::new(python);
    #[cfg(target_os = "macos")]
    let apple_limit = if role == "suffix" {
        let cut = plan
            .get(1)
            .and_then(|v| v.parse().ok())
            .ok_or_else(invalid)?;
        let required = kvalah_coordinator::paired::mlx_suffix_bytes(&plan[0], cut)?;
        let (_, _, limit, _) = super::mlx_preflight::Memory::sample()
            .and_then(|m| m.suffix_budget(monitor.governor.policy(), required))
            .map_err(|_| io::Error::other("Apple placement budget changed"))?;
        Some(limit)
    } else {
        None
    };
    // R1 retains the pinned numerical implementation and a single resident
    // session across the 36 local fits. Only the validated Rust plan selects it.
    if let Some(pin) = subset {
        kvalah_coordinator::paired::engine01::tail::verify(
            model,
            pin,
            cfg!(target_os = "macos"),
            || monitor.check(false),
        )?;
    }
    let mut adapter_plan = plan.to_vec();
    if engine && !native && !queue && !prefix {
        adapter_plan[0] = "tickets".into();
    }
    // R3 changes only placement. Keep exactly the R2 adapter contract.
    if adapter_plan.first().is_some_and(|p| p == "engine01-r3") {
        adapter_plan[0] = "engine01-r2".into();
    }
    let code = if prefix || subset.is_some() || export {
        concat!(
            include_str!("../../../../../../compute/python/kvalah_compute/engine_tail.py"),
            "\n",
            include_str!("../../../../../../compute/python/kvalah_compute/engine_adam.py"),
            "\n",
            include_str!("../../../../../../compute/python/kvalah_compute/cohort_stage.py")
        )
    } else if queue {
        concat!(
            include_str!("../../../../../../compute/python/kvalah_compute/engine_queue.py"),
            "\n",
            include_str!("../../../../../../compute/python/kvalah_compute/cohort_stage.py")
        )
    } else if native {
        concat!(
            include_str!("../../../../../../compute/python/kvalah_compute/engine_adam.py"),
            "\n",
            include_str!("../../../../../../compute/python/kvalah_compute/cohort_stage.py")
        )
    } else if adapter_plan
        .first()
        .is_some_and(|p| matches!(p.as_str(), "tickets" | "tickets-test"))
    {
        include_str!("../../../../../../compute/python/kvalah_compute/cohort_stage.py")
    } else if adapter_plan
        .first()
        .is_some_and(|p| matches!(p.as_str(), "cohort" | "ns" | "blind" | "profile"))
    {
        COHORT
    } else {
        CODE
    };
    #[cfg(target_os = "macos")]
    let code = if apple_limit.is_some() {
        include_str!("../../../../../../compute/python/kvalah_compute/mlx_stage.py")
    } else {
        code
    };
    #[cfg(windows)]
    cmd.env("CUDA_VISIBLE_DEVICES", uuid);
    cmd.args(["-I", "-B", "-u", "-c", code, role])
        .arg(model)
        .arg(path)
        .args(&adapter_plan)
        .env("HF_HUB_OFFLINE", "1")
        .env("TRANSFORMERS_OFFLINE", "1")
        .env("OMP_NUM_THREADS", "1")
        .env("MKL_NUM_THREADS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "macos")]
    if let Some(limit) = apple_limit {
        cmd.arg(limit.to_string());
    }
    permit.before_dispatch()?;
    monitor.execute(path, cmd, role, native, queue)?;
    permit.quiesced()?;
    Ok(())
}
impl Monitor {
    fn execute(
        &mut self,
        path: &Path,
        cmd: Command,
        role: &str,
        native: bool,
        queue: bool,
    ) -> io::Result<()> {
        self.execute_observed(path, cmd, role, native, queue, |_| Ok(()))
    }

    // The callback is never reached when the child group or ledger is uncertain.
    fn execute_observed(
        &mut self,
        path: &Path,
        cmd: Command,
        role: &str,
        native: bool,
        queue: bool,
        drained: impl FnOnce(bool) -> io::Result<()>,
    ) -> io::Result<()> {
        let monitor = self;
        let mut child = OwnedProcess::spawn(cmd)?;
        // On cancellation, telemetry loss or transport failure, drop the owned
        // job immediately. Only the retained outer supervisor may settle it.
        let result = monitor.drive(&mut child, role, native, queue, None);
        #[cfg(windows)]
        {
            result?;
            let wait = Instant::now();
            while child.try_wait()?.is_none() {
                if wait.elapsed() > Duration::from_secs(8) {
                    return Err(io::Error::other("stage shutdown timed out"));
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            child.drain_after_exit(Duration::from_secs(4))?;
        }
        #[cfg(not(windows))]
        child.terminate()?.ok_or_else(invalid)?;
        monitor
            .governor
            .settle_local_elapsed(preparation::moment(monitor.started));
        preparation::save_ledger(path, &monitor.governor).map_err(|_| invalid())?;
        #[cfg(not(windows))]
        {
            drained(result.is_ok())?;
            result?;
        }
        #[cfg(windows)]
        drained(true)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_campaign_frames_close_only_after_all_rows_and_the_terminal() -> io::Result<()> {
        for seq in 1..=129 {
            let request = campaign_frame(seq, 128, "capture-test")?;
            assert_eq!(request.last(), Some(&b'\n'));
            let value: Value = serde_json::from_slice(&request)?;
            assert_eq!(
                value,
                json!({"op":"next","seq":seq,"session":"capture-test"})
            );
        }
        let request: Value = serde_json::from_slice(&campaign_frame(130, 128, "capture-test")?)?;
        assert_eq!(request["op"], "close");
        assert!(campaign_frame(0, 128, "capture-test").is_err());
        assert!(campaign_frame(131, 128, "capture-test").is_err());
        Ok(())
    }
    #[test]
    fn close_is_delivered_once_without_waiting_for_more_input() {
        let data = b"{\"op\":\"close\"}\n{\"op\":\"step\"}\n";
        let reader = frames(&data[..], true);
        let last = reader.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(last, b"{\"op\":\"close\"}\n");
        assert_eq!(
            reader.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Disconnected)
        );
        // A message from the stage cannot close the command side.
        assert_eq!(frames(&data[..], false).iter().count(), 2);
    }
}
