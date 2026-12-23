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
use crate::ownership::WorkerOwnership;
#[cfg(windows)]
use crate::ownership::recovery::windows;
use base64::{Engine, engine::general_purpose::STANDARD};
use kvalah_governor::{Governor, Phase};
use kvalah_platform::OwnedProcess;
#[cfg(windows)]
use kvalah_platform::windows_sensors::{NvidiaGpu, nvml_status};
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
    short_score: Option<kvalah_memory_lab::short_campaign::ScoreFrames>,
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    duty: Option<duty::Duty>,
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
#[cfg(windows)]
const GPU_SENSOR_WINDOW: Duration = Duration::from_secs(2);

#[cfg(all(windows, feature = "memory-transfer-lab"))]
enum RefreshFailure {
    Sensor(io::Error),
    Scope(io::Error),
    Containment(io::Error),
}

#[cfg(all(windows, feature = "memory-transfer-lab"))]
fn refresh_nvml_client(
    profile: &Path,
    uuid: &str,
    deadline: Instant,
    generation: Option<u64>,
    guard: &dyn Fn() -> io::Result<()>,
) -> Result<(), RefreshFailure> {
    let late = || {
        RefreshFailure::Sensor(io::Error::new(
            io::ErrorKind::TimedOut,
            "NVML refresh deadline",
        ))
    };
    if Instant::now() >= deadline {
        return Err(late());
    }
    let mut command = Command::new(std::env::current_exe().map_err(RefreshFailure::Containment)?);
    command
        .arg(profile)
        .args(["--memory-nvml-refresh", uuid])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let spawn = Instant::now();
    let mut child = OwnedProcess::spawn(command).map_err(RefreshFailure::Containment)?;
    let spawn_time = spawn.elapsed();
    let (stdin, stdout, mut stderr) = child.take_pipes().map_err(RefreshFailure::Containment)?;
    drop(stdin);
    drop(stdout);
    let child_pid = child.id();
    let finish = |stderr: &mut std::process::ChildStderr, release: Duration, status: &str| {
        use std::io::Read;
        let mut bytes = Vec::new();
        let _ = stderr.take(4096).read_to_end(&mut bytes);
        let events: Vec<serde_json::Value> = bytes
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice(line).ok())
            .filter(|value: &serde_json::Value| value["nvml_helper_operation"].is_string())
            .collect();
        eprintln!(
            "{}",
            serde_json::json!({
                "state": "nvml-helper-terminal",
                "generation": generation.map(|value| value.to_string()),
                "pid": child_pid,
                "spawn_ms": spawn_time.as_millis(),
                "release_ms": release.as_millis(),
                "status": status,
                "events": events,
            }),
        );
    };
    let mut check_at = Instant::now() + Duration::from_millis(120);
    loop {
        let now = Instant::now();
        let scope_failure = if now >= check_at {
            check_at = now + Duration::from_millis(120);
            guard().err()
        } else {
            None
        };
        if scope_failure.is_some() || Instant::now() >= deadline {
            let release = Instant::now();
            if child
                .terminate()
                .map_err(RefreshFailure::Containment)?
                .is_none()
            {
                return Err(RefreshFailure::Containment(io::Error::other(
                    "NVML helper release was not confirmed",
                )));
            }
            finish(
                &mut stderr,
                release.elapsed(),
                if scope_failure.is_some() {
                    "scope-refused"
                } else {
                    "deadline"
                },
            );
            return Err(scope_failure.map_or_else(late, RefreshFailure::Scope));
        }
        if let Some(status) = child.try_wait().map_err(RefreshFailure::Containment)? {
            let release = Instant::now();
            let members = child
                .drain_after_exit(deadline.saturating_duration_since(Instant::now()))
                .map_err(RefreshFailure::Containment)?;
            if members != 0 {
                return Err(RefreshFailure::Containment(io::Error::other(
                    "NVML helper had unexpected Job members",
                )));
            }
            finish(
                &mut stderr,
                release.elapsed(),
                if status.success() {
                    "complete"
                } else {
                    "failed"
                },
            );
            if !status.success() {
                return Err(RefreshFailure::Sensor(io::Error::other(
                    "independent NVML client failed",
                )));
            }
            if Instant::now() >= deadline {
                return Err(late());
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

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

#[cfg(all(windows, feature = "memory-transfer-lab"))]
fn check_gpu_before_owner(
    deadline: Instant,
    mut observe: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    if deadline.saturating_duration_since(Instant::now()) < GPU_SENSOR_WINDOW {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "GPU admission deadline",
        ));
    }
    match observe() {
        Err(error)
            if error
                .get_ref()
                .is_some_and(|cause| cause.is::<GpuObservationDeadline>())
                && deadline.saturating_duration_since(Instant::now()) >= GPU_SENSOR_WINDOW =>
        {
            eprintln!(
                "{}",
                serde_json::json!({
                    "state": "gpu-telemetry-recheck-before-owner",
                    "detail": error.to_string(),
                }),
            );
            observe()
        }
        outcome => outcome,
    }
}

#[cfg(all(test, windows, feature = "memory-transfer-lab"))]
mod gpu_admission_tests {
    use super::*;

    fn sensor_timeout() -> io::Error {
        gpu_observation_deadline(GPU_SENSOR_WINDOW, "sample".into())
    }

    #[test]
    fn only_a_sensor_deadline_can_trigger_a_second_observation() {
        let deadline = Instant::now() + Duration::from_secs(6);
        for following in [Ok(()), Err(sensor_timeout())] {
            let succeeded = following.is_ok();
            let mut observations = [Err(sensor_timeout()), following].into_iter();
            let actual = check_gpu_before_owner(deadline, || observations.next().unwrap());
            assert_eq!(actual.is_ok(), succeeded);
            assert!(observations.next().is_none());
        }

        let mut observations = 0;
        let error = check_gpu_before_owner(deadline, || {
            observations += 1;
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "session authority timeout",
            ))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "session authority timeout");
        assert_eq!(observations, 1);
    }

    #[test]
    fn recheck_requires_a_live_scope_and_time_for_a_fresh_read() {
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut observations = 0;
        assert!(
            check_gpu_before_owner(deadline, || {
                observations += 1;
                Err(sensor_timeout())
            })
            .is_err()
        );
        assert_eq!(observations, 0);

        let now = Instant::now();
        let mut observations = [
            Err(sensor_timeout()),
            Err(io::ErrorKind::PermissionDenied.into()),
        ]
        .into_iter();
        let error = check_gpu_before_owner(now + Duration::from_secs(6), || {
            observations.next().unwrap()
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(observations.next().is_none());
    }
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
            short_score: None,
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            duty: None,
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
    fn initialize_nvml_before_owner(&mut self) -> io::Result<()> {
        if self.device.is_some() {
            return Ok(());
        }
        let guard = self.memory_guard.as_ref().ok_or_else(invalid)?;
        let expires = self.memory_deadline.ok_or_else(invalid)?;
        guard()?;
        let begin = Instant::now();
        // Device discovery is preparatory. Keep a separate fresh sensing
        // interval and never move the permission's absolute deadline.
        let end = expires
            .checked_sub(GPU_SENSOR_WINDOW)
            .ok_or_else(invalid)?
            .min(begin + GPU_SENSOR_WINDOW * 2);
        if begin >= end {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "insufficient time for NVML preparation",
            ));
        }

        let mut stages = Vec::new();
        let device = NvidiaGpu::open_observed(&self.uuid, &mut |operation, elapsed, ok, status| {
            if let Some(elapsed) = elapsed {
                stages.push(json!({
                    "operation": operation,
                    "elapsed_us": elapsed.as_micros(),
                    "ok": ok,
                    "status": status,
                }));
            }
        });
        let observed = Instant::now();
        let current = guard();
        eprintln!(
            "{}",
            json!({
                "state": "nvml-pre-owner-initialization",
                "generation": self.memory_generation.map(|value| value.to_string()),
                "elapsed_ms": observed.duration_since(begin).as_millis(),
                "guard_after_ms": observed.elapsed().as_millis(),
                "initialized": device.is_ok(),
                "late": Instant::now() > end,
                "stages": stages,
            })
        );
        current?;
        if Instant::now() > end {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "NVML preparation completed late",
            ));
        }
        self.device = Some(device?);
        Ok(())
    }

    #[cfg(windows)]
    /// A power transition can invalidate a device handle. Protected scoring
    /// keeps the pinned session and can refresh its utilization through a short-lived client.
    /// Every sample must still be fresh within one sensor interval.
    fn sample(&mut self) -> io::Result<kvalah_platform::windows_sensors::GpuSample> {
        #[cfg(feature = "memory-transfer-lab")]
        let retain_session = self.memory_guard.is_some();
        #[cfg(not(feature = "memory-transfer-lab"))]
        let retain_session = false;

        let start = Instant::now();
        #[cfg(feature = "memory-transfer-lab")]
        let deadline = self
            .memory_deadline
            .map_or(start + GPU_SENSOR_WINDOW, |limit| {
                limit.min(start + GPU_SENSOR_WINDOW)
            });
        for attempt in 0..=2 {
            let (action, reading) = match self.device.as_mut() {
                Some(device) if retain_session && attempt == 1 => (
                    "rebind",
                    device.refresh_handle().and_then(|()| device.sample()),
                ),
                Some(device) => ("sample", device.sample()),
                None => (
                    "open",
                    NvidiaGpu::open(&self.uuid).and_then(|device| {
                        let reading = device.sample();
                        if reading.is_ok() || (retain_session && attempt == 0) {
                            self.device = Some(device);
                        }
                        reading
                    }),
                ),
            };
            #[cfg(feature = "memory-transfer-lab")]
            let (action, reading) = if reading
                .as_ref()
                .is_err_and(kvalah_platform::windows_sensors::nvml_utilization_unknown)
                && let (Some(guard), Some(device)) =
                    (self.memory_guard.as_ref(), self.device.as_ref())
            {
                let detected = start.elapsed();
                let guard_start = Instant::now();
                guard()?;
                let guard_before = guard_start.elapsed();
                let profile = self
                    .revoked
                    .as_deref()
                    .and_then(Path::parent)
                    .ok_or_else(invalid)?;
                let helper_start = Instant::now();
                let refresh = refresh_nvml_client(
                    profile,
                    &self.uuid,
                    deadline,
                    self.memory_generation,
                    guard,
                );
                let helper_time = helper_start.elapsed();
                let device_ready = match refresh {
                    Err(RefreshFailure::Containment(error)) => {
                        return Err(io::Error::other(format!(
                            "NVML helper containment: {error}"
                        )));
                    }
                    Err(RefreshFailure::Scope(error)) => return Err(error),
                    Err(RefreshFailure::Sensor(error)) => Err(error),
                    Ok(()) => Ok(()),
                };
                let guard_start = Instant::now();
                let current = guard();
                let guard_after = guard_start.elapsed();
                let sample_start = Instant::now();
                let refreshed = match current {
                    Err(error) => {
                        eprintln!(
                            "{}",
                            serde_json::json!({
                                "state": "nvml-refresh-scope-refused",
                                "generation": self.memory_generation.map(|value| value.to_string()),
                                "guard_before_ms": guard_before.as_millis(),
                                "helper_ms": helper_time.as_millis(),
                                "guard_after_ms": guard_after.as_millis(),
                            }),
                        );
                        return Err(error);
                    }
                    Ok(()) => device_ready.and_then(|()| {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "deadline before parent GPU observation",
                            ));
                        }
                        device.sample()
                    }),
                };
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "state": "nvml-refresh",
                        "generation": self.memory_generation.map(|value| value.to_string()),
                        "detected_at_ms": detected.as_millis(),
                        "since_last_success_ms": self.last_gpu_sample.map(|at| at.elapsed().as_millis()),
                        "guard_before_ms": guard_before.as_millis(),
                        "helper_ms": helper_time.as_millis(),
                        "guard_after_ms": guard_after.as_millis(),
                        "parent_sample_ms": sample_start.elapsed().as_millis(),
                        "sample_obtained": refreshed.is_ok(),
                    }),
                );
                if refreshed.is_ok() && start.elapsed() <= GPU_SENSOR_WINDOW {
                    eprintln!(
                        "physical stage recovered NVML utilization after {} ms",
                        start.elapsed().as_millis()
                    );
                }
                ("refresh-utilization", refreshed)
            } else {
                (action, reading)
            };
            let elapsed = start.elapsed();
            #[cfg(feature = "memory-transfer-lab")]
            if self
                .memory_deadline
                .is_some_and(|limit| Instant::now() >= limit)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "MT01 GPU observation outlived the session",
                ));
            }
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
                Ok(sample) => {
                    #[cfg(feature = "memory-transfer-lab")]
                    {
                        self.last_gpu_sample = Some(Instant::now());
                    }
                    return Ok(sample);
                }
                Err(e)
                    if nvml_status(&e) == Some(999)
                        && action != "refresh-utilization"
                        && attempt < 2
                        && elapsed < Duration::from_millis(180) =>
                {
                    if !retain_session || attempt != 0 {
                        self.device = None;
                    }
                    eprintln!(
                        "physical stage retrying GPU telemetry after {} ms ({action}: {e})",
                        elapsed.as_millis()
                    );
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    return Err(gpu_observation_deadline(elapsed, format!("{action}: {e}")));
                }
                Err(e) => return Err(e),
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
        if self.coexist.is_some() {
            let wait = Instant::now();
            let mut waiting_reported = false;
            loop {
                self.check(initial)?;
                if let Some(cap) = self.coexist.as_ref().and_then(coexist::Runtime::gpu_share) {
                    return Ok(cap);
                }
                if initial && self.memory_guard.is_some() && !waiting_reported {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "state": "waiting-governor",
                            "elapsed_ms": self.started.elapsed().as_millis(),
                        })
                    );
                    waiting_reported = true;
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
        let _ = initial;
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
                if self.duty.as_ref().is_some_and(|duty| duty.remaining() > 0) {
                    std::thread::sleep(Duration::from_millis(60));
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
    ) -> io::Result<()> {
        let (mut input, output, errors) = child.take_pipes()?;
        std::thread::spawn(move || {
            let _ = io::copy(&mut errors.take(32768), &mut io::stderr());
        });
        let peer = frames(io::stdin(), true);
        let messages = frames(output, false);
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
                let frame = self.receive(&peer)?;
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
                let (mut value, steps, local) = x.run(self, &messages, &mut input)?;
                private = local;
                value["result"]["engine"] = steps;
                value
            } else if queue && seq > 0 {
                serde_json::from_slice(&self.receive_by(&messages, dispatched, 20)?)?
            } else {
                serde_json::from_slice(&self.receive(&messages)?)?
            };
            if res["seq"] != seq || res["role"] != role {
                return Err(invalid());
            }
            #[cfg(all(windows, feature = "memory-transfer-lab"))]
            if let Some(score) = &mut self.short_score {
                score.observe(seq, &session, &res["data"])?;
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
        let result = monitor.drive(&mut child, role, native, queue);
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
