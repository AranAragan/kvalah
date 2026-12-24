//! Bounded, read-only GPU observations for the Windows memory lab.
use kvalah_platform::{
    OwnedProcess,
    windows_sensors::{GpuSample, NvidiaGpu, nvml_status, nvml_utilization_unknown},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    ffi::OsString,
    io::{self, BufRead, BufReader, Read, Write},
    process::{ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

pub(crate) const SAMPLE_WINDOW: Duration = Duration::from_secs(2);
const PREPARE_WINDOW: Duration = Duration::from_secs(4);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const GUARD_INTERVAL: Duration = Duration::from_millis(100);
const MAX_REPLY: u64 = 4096;
const SAMPLE: u8 = 1;
const CLOSE: u8 = 2;

#[derive(Debug)]
pub(crate) enum Failure {
    Scope(io::Error),
    Deadline,
    Driver {
        stage: &'static str,
        status: Option<i32>,
    },
    Child(io::Error),
    Containment(io::Error),
}

impl Failure {
    pub(crate) fn retryable(&self) -> bool {
        matches!(
            self,
            Self::Deadline
                | Self::Driver {
                    stage: "utilization",
                    status: Some(999)
                }
        )
    }

    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Scope(_) => "authority_refused",
            Self::Deadline => "gpu_sample_deadline",
            Self::Driver {
                stage: "utilization",
                status: Some(999),
            } => "gpu_utilization_unknown",
            Self::Driver { .. } => "gpu_driver_failed",
            Self::Child(_) => "gpu_sensor_child_failed",
            Self::Containment(_) => "cleanup_failed",
        }
    }
}

impl From<Failure> for io::Error {
    fn from(fault: Failure) -> Self {
        match fault {
            Failure::Scope(error) => error,
            Failure::Deadline => io::Error::new(io::ErrorKind::TimedOut, "GPU sensor deadline"),
            Failure::Driver { stage, status } => io::Error::other(format!(
                "GPU sensor {stage} failed (NVML status {status:?})"
            )),
            Failure::Child(error) => io::Error::other(format!("GPU sensor child: {error}")),
            Failure::Containment(error) => io::Error::other(format!("GPU sensor Job: {error}")),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Step {
        operation: String,
        worker_mono_us: u64,
        elapsed_us: Option<u64>,
        ok: Option<bool>,
        status: Option<i32>,
    },
    Ready,
    Sample {
        total_bytes: u64,
        used_bytes: u64,
        free_bytes: u64,
        utilization_pct: u32,
        temperature_c: u32,
    },
    Fault {
        stage: DriverStage,
        status: Option<i32>,
    },
    Closed,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum DriverStage {
    Initialize,
    Sample,
    Utilization,
}

impl DriverStage {
    fn name(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::Sample => "sample",
            Self::Utilization => "utilization",
        }
    }
}

fn write_reply(mut pipe: impl Write, reply: Reply) -> io::Result<()> {
    serde_json::to_writer(&mut pipe, &reply)?;
    pipe.write_all(b"\n")?;
    pipe.flush()
}

/// Entry point of the owned sensor child. It takes no profile, data or route.
pub(crate) fn worker(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let uuid = args.next().and_then(|arg| arg.into_string().ok());
    let parent = args.next().and_then(|arg| arg.into_string().ok());
    let (Some(uuid), Some(parent)) = (uuid, parent) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if args.next().is_some() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let parent = serde_json::from_str(&parent)?;
    kvalah_platform::check_supervised_parent(parent)?;
    let output = io::stdout().lock();
    let input = io::stdin().lock();
    sensor(input, output, &uuid)
}

fn sensor(mut input: impl Read, mut output: impl Write, uuid: &str) -> io::Result<()> {
    let started = Instant::now();
    let mut emit = |reply| write_reply(&mut output, reply);
    let opening = NvidiaGpu::open_observed(uuid, &mut driver_observer(started, &mut emit));
    let mut device = match opening {
        Ok(device) => device,
        Err(error) => {
            return emit(Reply::Fault {
                stage: DriverStage::Initialize,
                status: nvml_status(&error),
            });
        }
    };
    emit(Reply::Ready)?;
    let mut request = [0];
    loop {
        match input.read_exact(&mut request) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        }
        match request[0] {
            SAMPLE => {
                let reading = {
                    let mut observe = driver_observer(started, &mut emit);
                    let mut reading = device.sample_observed(&mut observe);
                    if reading.as_ref().is_err_and(nvml_utilization_unknown) {
                        let begin = Instant::now();
                        observe("rebind", None, false, None);
                        let rebound = device.refresh_handle();
                        observe(
                            "rebind",
                            Some(begin.elapsed()),
                            rebound.is_ok(),
                            rebound.as_ref().err().and_then(nvml_status),
                        );
                        reading = rebound.and_then(|()| device.sample_observed(&mut observe));
                    }
                    reading
                };
                emit(match reading {
                    Ok(sample) => Reply::Sample {
                        total_bytes: sample.total_bytes,
                        used_bytes: sample.used_bytes,
                        free_bytes: sample.free_bytes,
                        utilization_pct: sample.utilization_pct,
                        temperature_c: sample.temperature_c,
                    },
                    Err(error) => Reply::Fault {
                        stage: if nvml_utilization_unknown(&error) {
                            DriverStage::Utilization
                        } else {
                            DriverStage::Sample
                        },
                        status: nvml_status(&error),
                    },
                })?;
            }
            CLOSE => {
                emit(Reply::Step {
                    operation: "shutdown_and_library_release".into(),
                    worker_mono_us: started.elapsed().as_micros() as u64,
                    elapsed_us: None,
                    ok: None,
                    status: None,
                })?;
                let start = Instant::now();
                drop(device);
                emit(Reply::Step {
                    operation: "shutdown_and_library_release".into(),
                    worker_mono_us: started.elapsed().as_micros() as u64,
                    elapsed_us: Some(start.elapsed().as_micros() as u64),
                    ok: Some(true),
                    status: None,
                })?;
                return emit(Reply::Closed);
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

fn driver_observer(
    started: Instant,
    emit: &mut impl FnMut(Reply) -> io::Result<()>,
) -> impl FnMut(&'static str, Option<Duration>, bool, Option<i32>) + '_ {
    move |operation, elapsed, ok, status| {
        let _ = emit(Reply::Step {
            operation: operation.into(),
            worker_mono_us: started.elapsed().as_micros() as u64,
            elapsed_us: elapsed.map(|time| time.as_micros() as u64),
            ok: elapsed.map(|_| ok),
            status,
        });
    }
}

fn replies(pipe: impl Read + Send + 'static) -> Receiver<Reply> {
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut pipe = BufReader::new(pipe);
        loop {
            let mut line = Vec::new();
            if pipe
                .by_ref()
                .take(MAX_REPLY)
                .read_until(b'\n', &mut line)
                .is_err()
                || !line.ends_with(b"\n")
            {
                break;
            }
            let Ok(reply) = serde_json::from_slice(&line) else {
                break;
            };
            if send.send(reply).is_err() {
                break;
            }
        }
    });
    receive
}

fn live(deadline: Instant, guard: &dyn Fn() -> io::Result<()>) -> Result<(), Failure> {
    guard().map_err(Failure::Scope)?;
    if Instant::now() >= deadline {
        return Err(Failure::Deadline);
    }
    Ok(())
}

fn receive(
    replies: &Receiver<Reply>,
    deadline: Instant,
    guard: &dyn Fn() -> io::Result<()>,
    mut step: impl FnMut(&Reply),
) -> Result<Reply, Failure> {
    live(deadline, guard)?;
    let mut check_at = Instant::now() + GUARD_INTERVAL;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(Failure::Deadline);
        }
        if now >= check_at {
            live(deadline, guard)?;
            check_at = Instant::now() + GUARD_INTERVAL;
        }
        match replies.recv_timeout(deadline.saturating_duration_since(now).min(POLL_INTERVAL)) {
            Ok(reply @ Reply::Step { .. }) => step(&reply),
            Ok(reply) => {
                live(deadline, guard)?;
                return match reply {
                    Reply::Fault { stage, status } => Err(Failure::Driver {
                        stage: stage.name(),
                        status,
                    }),
                    _ => Ok(reply),
                };
            }
            Err(RecvTimeoutError::Timeout) => (),
            Err(RecvTimeoutError::Disconnected) => {
                live(deadline, guard)?;
                return Err(Failure::Child(io::ErrorKind::UnexpectedEof.into()));
            }
        }
    }
}

fn protocol_error() -> Failure {
    Failure::Child(io::Error::new(
        io::ErrorKind::InvalidData,
        "unexpected GPU sensor response",
    ))
}

pub(crate) struct Client {
    child: OwnedProcess,
    pid: u32,
    input: Option<ChildStdin>,
    replies: Receiver<Reply>,
    generation: u64,
    started: Instant,
    sequence: u64,
    active: bool,
}

impl Client {
    fn note(&mut self, state: &str, detail: impl Serialize) {
        eprintln!(
            "{}",
            json!({
                "event": "mt013-nvml",
                "state": state,
                "generation": self.generation.to_string(),
                "pid": self.pid,
                "parent": std::process::id(),
                "sequence": self.sequence,
                "mono_ns": self.started.elapsed().as_nanos().to_string(),
                "detail": detail,
            })
        );
        self.sequence += 1;
    }

    pub(crate) fn start(
        uuid: &str,
        generation: u64,
        started: Instant,
        expires: Instant,
        guard: &dyn Fn() -> io::Result<()>,
    ) -> Result<Self, Failure> {
        let begin = Instant::now();
        let deadline = expires
            .checked_sub(SAMPLE_WINDOW)
            .ok_or(Failure::Deadline)?
            .min(begin + PREPARE_WINDOW);
        live(deadline, guard)?;
        let birth = kvalah_platform::current_process_birth().map_err(Failure::Containment)?;
        let mut command = Command::new(std::env::current_exe().map_err(Failure::Containment)?);
        command
            .env_clear()
            .arg("--memory-nvml-sensor")
            .arg(uuid)
            .arg(
                serde_json::to_string(&(std::process::id(), birth))
                    .map_err(|error| Failure::Containment(io::Error::other(error)))?,
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = OwnedProcess::spawn(command).map_err(Failure::Containment)?;
        let pid = child.id().ok_or_else(protocol_error)?;
        let (input, output, error_output) = child.take_pipes().map_err(Failure::Containment)?;
        drop(error_output);
        let mut client = Self {
            child,
            pid,
            input: Some(input),
            replies: replies(output),
            generation,
            started,
            sequence: 0,
            active: true,
        };
        client.note(
            "spawned",
            json!({"elapsed_ms": begin.elapsed().as_millis()}),
        );
        let result = client.await_reply(deadline, guard).and_then(|reply| {
            if matches!(reply, Reply::Ready) {
                Ok(())
            } else {
                Err(protocol_error())
            }
        });
        if let Err(fault) = result {
            client.note("preparation_failed", fault.code());
            client.abort()?;
            return Err(fault);
        }
        client.note("ready", json!({"elapsed_ms": begin.elapsed().as_millis()}));
        Ok(client)
    }

    fn await_reply(
        &mut self,
        deadline: Instant,
        guard: &dyn Fn() -> io::Result<()>,
    ) -> Result<Reply, Failure> {
        let mut steps = Vec::new();
        let result = receive(&self.replies, deadline, guard, |step| {
            if steps.len() < 32 {
                steps.push(serde_json::to_value(step).expect("serializable sensor event"));
            }
        });
        for event in steps {
            self.note("driver", event);
        }
        result
    }

    fn send(&mut self, request: u8) -> Result<(), Failure> {
        self.input
            .as_mut()
            .ok_or_else(protocol_error)?
            .write_all(&[request])
            .map_err(Failure::Child)
    }

    pub(crate) fn sample(
        &mut self,
        deadline: Instant,
        guard: &dyn Fn() -> io::Result<()>,
    ) -> Result<GpuSample, Failure> {
        live(deadline, guard)?;
        let begin = Instant::now();
        self.note("sample_requested", ());
        self.send(SAMPLE)?;
        let Reply::Sample {
            total_bytes,
            used_bytes,
            free_bytes,
            utilization_pct,
            temperature_c,
        } = self.await_reply(deadline, guard)?
        else {
            return Err(protocol_error());
        };
        live(deadline, guard)?;
        self.note(
            "sample_received",
            json!({"elapsed_ms": begin.elapsed().as_millis()}),
        );
        Ok(GpuSample {
            total_bytes,
            used_bytes,
            free_bytes,
            utilization_pct,
            temperature_c,
        })
    }

    pub(crate) fn finish(
        &mut self,
        expires: Instant,
        guard: &dyn Fn() -> io::Result<()>,
    ) -> Result<(), Failure> {
        let begin = Instant::now();
        let deadline = expires.min(begin + SAMPLE_WINDOW);
        let result = (|| {
            live(deadline, guard)?;
            self.send(CLOSE)?;
            if !matches!(self.await_reply(deadline, guard)?, Reply::Closed) {
                return Err(protocol_error());
            }
            self.input.take();
            loop {
                live(deadline, guard)?;
                if let Some(status) = self.child.try_wait().map_err(Failure::Containment)? {
                    let members = self
                        .child
                        .drain_after_exit(deadline.saturating_duration_since(Instant::now()))
                        .map_err(Failure::Containment)?;
                    self.active = false;
                    self.note(
                        "job_exited",
                        json!({
                            "unexpected_members": members,
                            "exit_success": status.success(),
                            "job_empty": true,
                        }),
                    );
                    if members != 0 || !status.success() {
                        return Err(Failure::Containment(io::Error::other(
                            "GPU sensor exited without a clean empty Job",
                        )));
                    }
                    live(deadline, guard)?;
                    return Ok(());
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        })();
        if let Err(fault) = result {
            self.note("close_failed", fault.code());
            self.abort()?;
            return Err(fault);
        }
        self.note(
            "closed",
            json!({"elapsed_ms": begin.elapsed().as_millis(), "job_empty": true}),
        );
        Ok(())
    }

    pub(crate) fn abort(&mut self) -> Result<(), Failure> {
        if !self.active {
            return Ok(());
        }
        self.input.take();
        let begin = Instant::now();
        let released = self.child.terminate().and_then(|exit| {
            exit.ok_or_else(|| io::Error::other("GPU sensor Job termination unconfirmed"))
        });
        self.note(
            "abort",
            json!({"elapsed_ms": begin.elapsed().as_millis(), "job_empty": released.is_ok()}),
        );
        self.active = released.is_err();
        released.map(|_| ()).map_err(Failure::Containment)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn clock_and_authority_failures_are_distinct_before_accepting_a_reply() {
        let (tx, rx) = mpsc::channel();
        tx.send(Reply::Ready).unwrap();
        let calls = Cell::new(0);
        let revoked = || {
            calls.set(calls.get() + 1);
            if calls.get() > 1 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        };
        let scope = receive(&rx, Instant::now() + SAMPLE_WINDOW, &revoked, |_| {}).unwrap_err();
        assert!(matches!(scope, Failure::Scope(_)));
        assert!(!scope.retryable());
        let expired = receive(&rx, Instant::now(), &|| Ok(()), |_| {}).unwrap_err();
        assert!(matches!(expired, Failure::Deadline));
    }

    #[test]
    fn a_waiting_driver_call_observes_revocation_before_its_soft_deadline() {
        let (_tx, rx) = mpsc::channel();
        let begin = Instant::now();
        let waiting = || {
            if begin.elapsed() >= GUARD_INTERVAL {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        };
        let halted = receive(&rx, begin + SAMPLE_WINDOW, &waiting, |_| {}).unwrap_err();
        assert!(matches!(halted, Failure::Scope(_)));
        assert!(!halted.retryable());
    }

    #[test]
    fn incomplete_sensor_reply_expires_and_unknown_utilization_is_typed() {
        let (tx, rx) = mpsc::channel();
        let missed = receive(
            &rx,
            Instant::now() + Duration::from_millis(40),
            &|| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(missed, Failure::Deadline));
        tx.send(Reply::Fault {
            stage: DriverStage::Utilization,
            status: Some(999),
        })
        .unwrap();
        let unknown = receive(&rx, Instant::now() + SAMPLE_WINDOW, &|| Ok(()), |_| {}).unwrap_err();
        assert!(unknown.retryable());
        assert_eq!(unknown.code(), "gpu_utilization_unknown");
        drop(tx);
        assert!(matches!(
            receive(&rx, Instant::now() + SAMPLE_WINDOW, &|| Ok(()), |_| {}),
            Err(Failure::Child(_))
        ));
    }
}
