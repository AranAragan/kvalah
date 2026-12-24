//! Native process and event-file supervision for the protected numerical worker.
use super::{fragment, lab};
use kvalah_memory_lab::stop_evidence::CUDA_STOP_STAGES;
use kvalah_platform::{appcontainer, require_single_file_link};
use kvalah_protocol::hash::sha256_reader;
use kvalah_storage::Directory;
use serde_json::{Value, json};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{
        Arc,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MEMORY: usize = 4 << 30;
const FILE_LIMIT: u64 = 65_536;
const DIAGNOSTIC_LIMIT: usize = 32_768;
const POLL: Duration = Duration::from_millis(8);

pub(in super::super) struct Launch<'a> {
    pub package: &'a str,
    pub sid_pin: &'a str,
    pub runtime: &'a Path,
    pub image_pin: &'a str,
    pub script: &'a str,
    pub packet: &'a str,
    pub denied: &'a [PathBuf],
    pub uuid: &'a str,
    pub cpu: u8,
    pub rows: u32,
    pub deadline: Instant,
    pub predictions_capture: Option<Directory>,
    pub stop_progress_generation: Option<u64>,
}

pub(in super::super) struct Worker {
    process: Arc<appcontainer::Process>,
    input: Permits,
    output: Receiver<Vec<u8>>,
    capture: Option<JoinHandle<io::Result<Vec<u8>>>>,
}

struct Permits(SyncSender<Vec<u8>>);
impl Write for Permits {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        ensure(
            data.len() <= 1024 && data.last() == Some(&b'\n'),
            "invalid CUDA permit record",
        )?;
        self.0
            .send(data.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "CUDA permit channel closed"))?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn ensure(valid: bool, message: &'static str) -> io::Result<()> {
    valid
        .then_some(())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, message))
}

fn environment(
    result: &Path,
    uuid: &str,
) -> io::Result<std::collections::BTreeMap<&'static str, OsString>> {
    let mut fields = appcontainer::laboratory_environment(result)?;
    for name in [
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "ProgramFiles",
        "ProgramData",
        "PROCESSOR_ARCHITECTURE",
        "NUMBER_OF_PROCESSORS",
    ] {
        let value = std::env::var_os(name).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing CUDA environment member {name}"),
            )
        })?;
        fields.insert(name, value);
    }
    fields.insert("CUDA_VISIBLE_DEVICES", uuid.into());
    fields.insert(
        "TORCHINDUCTOR_CACHE_DIR",
        result.join("inductor").into_os_string(),
    );
    for name in ["OMP_NUM_THREADS", "MKL_NUM_THREADS", "OPENBLAS_NUM_THREADS"] {
        fields.insert(name, "1".into());
    }
    Ok(fields)
}

impl Worker {
    pub(in super::super) fn start(launch: Launch<'_>) -> io::Result<Self> {
        let started = Instant::now();
        ensure(
            started < launch.deadline
                && launch.rows > 0
                && launch.rows <= 128
                && launch.denied.len() == 4
                && launch.denied.iter().all(|file| file.is_file()),
            "protected CUDA request or denial controls changed",
        )?;
        let sid = appcontainer::canonical_sid(launch.package)?;
        ensure(
            lab::digest(sid.as_bytes()) == launch.sid_pin,
            "protected CUDA SID pin differs",
        )?;
        let result = fragment::package_home(launch.package)?.join("mt01");
        fs::create_dir(&result)?;
        let directory = Directory::open(&result).map_err(io::Error::other)?;
        let image = launch.runtime.join("pythonw.exe");
        let checked = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&image)?;
        let metadata = checked.metadata()?;
        ensure(
            metadata.is_file()
                && metadata.file_attributes() & 0x400 == 0
                && metadata.len() <= 64 << 20
                && sha256_reader(&checked)?.to_string() == launch.image_pin,
            "protected CUDA interpreter changed before process creation",
        )?;
        let mut arguments = vec![
            OsStr::new("-I"),
            OsStr::new("-B"),
            OsStr::new("-S"),
            OsStr::new("-c"),
            OsStr::new(launch.script),
            OsStr::new(launch.packet),
            OsStr::new(&sid),
            result.as_os_str(),
        ];
        arguments.extend(launch.denied.iter().map(|path| path.as_os_str()));
        ensure(
            Instant::now() < launch.deadline,
            "protected CUDA launch deadline",
        )?;
        let mut environment = environment(&result, launch.uuid)?;
        if launch.stop_progress_generation.is_some() {
            ensure(
                launch.rows == 1,
                "CUDA Stop timing requires the single-row qualification",
            )?;
            environment.insert("KVALAH_MT013_CAPTURE_STOP_PROGRESS", "1".into());
        }
        let process = Arc::new(appcontainer::Process::start(appcontainer::Launch {
            package: launch.package,
            executable: &image,
            working_directory: launch.runtime,
            arguments: &arguments,
            environment,
            cpu_percent: launch.cpu,
            process_memory: MEMORY,
        })?);
        let (observed, bytes) = process.before_resume();
        let mut diagnostics = Vec::new();
        let published = record(
            &mut diagnostics,
            "short_cuda_job",
            json!({
                "pid":process.pid(), "parent":std::process::id(), "creation_ticks":process.creation_ticks().to_string(),
                "binary_sha256":launch.image_pin, "appcontainer":true, "appcontainer_sid_sha256":launch.sid_pin,
                "capabilities":0, "handles":0, "cpu_pct":launch.cpu, "memory_limit_bytes":MEMORY,
                "job_members":1, "job_member_limit":1, "child_process_policy":"restricted",
                "clock":"windows-query-performance-counter",
            "observed_ns":observed.to_string(), "process_read_bytes":bytes,
            }),
        );
        if let Err(error) = published {
            return match process.terminate(Instant::now() + Duration::from_secs(3)) {
                Ok(_) => Err(error),
                Err(cleanup) => Err(io::Error::other(format!(
                    "{error}. CUDA Job unconfirmed: {cleanup}"
                ))),
            };
        }
        let (request, control) = mpsc::sync_channel(1);
        let (response, output) = mpsc::sync_channel(1);
        let worker = Arc::clone(&process);
        let rows = launch.rows;
        let deadline = launch.deadline;
        let predictions_capture = launch.predictions_capture;
        let stop_progress = launch
            .stop_progress_generation
            .map(|generation| StopProgress {
                next: 0,
                previous_ns: observed,
                generation,
            });
        let capture = thread::Builder::new()
            .name("mt01-cuda-observer".into())
            .spawn(move || {
                let observation = Observation {
                    process: worker,
                    directory,
                    result,
                    rows,
                    deadline,
                    started,
                    observed,
                    bytes,
                    diagnostics,
                    predictions_capture,
                    stop_progress,
                };
                observation.run(control, response)
            });
        let capture = match capture {
            Ok(capture) => capture,
            Err(error) => {
                return match process.terminate(Instant::now() + Duration::from_secs(3)) {
                    Ok(_) => Err(error),
                    Err(cleanup) => Err(io::Error::other(format!(
                        "{error}. CUDA Job unconfirmed: {cleanup}"
                    ))),
                };
            }
        };
        Ok(Self {
            process,
            input: Permits(request),
            output,
            capture: Some(capture),
        })
    }

    pub(in super::super) fn drive(
        &mut self,
        monitor: &mut super::super::Monitor,
        rows: Option<u32>,
    ) -> io::Result<()> {
        monitor.campaign_diagnostics = self.capture.take();
        monitor.drive_frames(
            "evaluate",
            false,
            false,
            rows,
            &mut self.input,
            &self.output,
        )
    }

    pub(in super::super) fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        self.process
            .try_wait()
            .map(|code| code.map(ExitStatus::from_raw))
    }

    pub(in super::super) fn drain(&self, timeout: Duration) -> io::Result<()> {
        self.process.drain(Instant::now() + timeout).map(|_| ())
    }

    pub(in super::super) fn terminate(&self) -> io::Result<Option<ExitStatus>> {
        self.process
            .terminate(Instant::now() + Duration::from_secs(8))?;
        self.try_wait()
    }

    pub(in super::super) fn pid(&self) -> u32 {
        self.process.pid()
    }
}

struct Observation {
    process: Arc<appcontainer::Process>,
    directory: Directory,
    result: PathBuf,
    rows: u32,
    deadline: Instant,
    started: Instant,
    observed: u64,
    bytes: u64,
    diagnostics: Vec<u8>,
    predictions_capture: Option<Directory>,
    stop_progress: Option<StopProgress>,
}

struct StopProgress {
    next: usize,
    previous_ns: u64,
    generation: u64,
}

impl Observation {
    fn run(
        mut self,
        control: Receiver<Vec<u8>>,
        response: SyncSender<Vec<u8>>,
    ) -> io::Result<Vec<u8>> {
        let result = self.exchange(control, response);
        if let Err(error) = &result {
            eprintln!(
                "{}",
                json!({"event":"mt013-cuda-observer-failed","pid":self.process.pid(),
                "error_kind":format!("{:?}",error.kind()),"reason":error.to_string()})
            );
        }
        result?;
        Ok(self.diagnostics)
    }

    fn exchange(
        &mut self,
        control: Receiver<Vec<u8>>,
        response: SyncSender<Vec<u8>>,
    ) -> io::Result<()> {
        for ordinal in 0..=self.rows {
            let name = format!("event-{ordinal}");
            let item = self.read(ordinal, &name)?;
            if ordinal != 0 {
                let bytes = self.process.read_bytes()?;
                let stamp = appcontainer::monotonic_ns()?;
                verify_read(&item["data"], self.observed, stamp, self.bytes, bytes)?;
                record(
                    &mut self.diagnostics,
                    "short_cuda_io",
                    json!({
                        "pid":self.process.pid(), "index":ordinal, "bytes_before":self.bytes,
                        "bytes_after":bytes, "observed_ns":stamp.to_string(),
                    }),
                )?;
                self.observed = stamp;
                self.bytes = bytes;
            }
            send(&response, ordinal, item, self.started)?;
            let request = loop {
                self.live()?;
                match control.recv_timeout(POLL) {
                    Ok(value) => break value,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "CUDA permit sender closed",
                        ));
                    }
                }
            };
            let command: Value = serde_json::from_slice(&request)?;
            ensure(
                command["seq"] == ordinal + 1 && command["op"] == "next",
                "CUDA permit is out of sequence",
            )?;
            self.live()?;
            self.started = Instant::now();
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.result.join(format!("permit-{}", ordinal + 1)))?;
        }
        let exit = loop {
            if let Some(code) = self.process.try_wait()? {
                break code;
            }
            self.live()?;
            thread::sleep(POLL);
        };
        let exited = appcontainer::monotonic_ns()?;
        let drained = self.process.drain(
            self.deadline
                .min(Instant::now() + Duration::from_millis(500)),
        )?;
        record(
            &mut self.diagnostics,
            "short_cuda_job_empty",
            json!({
                "pid":self.process.pid(), "members":0, "total_members":drained.members,
                "exit_code":exit, "exited_ns":exited.to_string(),
                "observed_ns":appcontainer::monotonic_ns()?.to_string(),
            }),
        )?;
        ensure(exit == 0, "isolated CUDA worker exited with failure")?;
        let terminal = self.file("terminal.json")?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "missing isolated CUDA terminal")
        })?;
        ensure(
            terminal["pid"] == self.process.pid()
                && terminal["steps"] == self.rows
                && terminal["frozen"] == true,
            "isolated CUDA terminal scope differs",
        )?;
        if let Some(capture) = &self.predictions_capture {
            let predictions = self.file_bytes("predictions.json")?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "missing isolated CUDA predictions")
            })?;
            ensure(
                terminal["outputs"]["predictions.json"] == lab::digest(&predictions),
                "isolated CUDA predictions differ from the terminal digest",
            )?;
            self.live()?;
            capture
                .create(crate::memory_evidence::CAMPAIGN_PREDICTIONS, &predictions)
                .map_err(io::Error::other)?;
            self.live()?;
        }
        send(
            &response,
            self.rows + 1,
            json!({"terminal": terminal}),
            self.started,
        )
    }

    fn live(&self) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "isolated CUDA observation deadline",
            ));
        }
        Ok(())
    }

    fn read(&mut self, ordinal: u32, name: &str) -> io::Result<Value> {
        loop {
            self.live()?;
            self.observe_stop_progress(ordinal)?;
            if let Some(item) = self.file(name)? {
                self.observe_stop_progress(ordinal)?;
                ensure(
                    item["pid"] == self.process.pid() && item["index"] == ordinal,
                    "CUDA event belongs to another process or ordinal",
                )?;
                if let Some(progress) = &self.stop_progress {
                    ensure(
                        progress.next == CUDA_STOP_STAGES.len()
                            || progress.next / 2 > ordinal as usize,
                        "CUDA event is missing its Stop phase observation",
                    )?;
                }
                return Ok(item);
            }
            if self.process.try_wait()?.is_some() {
                return Err(io::Error::other(
                    "isolated CUDA worker exited before its event",
                ));
            }
            thread::sleep(POLL);
        }
    }

    fn observe_stop_progress(&mut self, ordinal: u32) -> io::Result<()> {
        let Some(mut progress) = self.stop_progress.take() else {
            return Ok(());
        };
        while let Some(&stage) = CUDA_STOP_STAGES.get(progress.next) {
            if progress.next / 2 != ordinal as usize {
                break;
            }
            let Some(mark) = self.file(&format!("progress-{stage}"))? else {
                break;
            };
            let witnessed = appcontainer::monotonic_ns()?;
            let pid = self.process.pid();
            let qpc = stop_progress_stamp(&mark, stage, pid, progress.previous_ns, witnessed)?;
            record(
                &mut self.diagnostics,
                "short_cuda_phase",
                json!({
                    "stage":stage,"ordinal":ordinal,"pid":pid,"parent":std::process::id(),
                    "generation":progress.generation.to_string(),"worker_qpc_ns":qpc.to_string(),
                    "observed_qpc_ns":witnessed.to_string(),"boot_ms":kvalah_platform::kernel_uptime_ms(),
                }),
            )?;
            progress.previous_ns = qpc;
            progress.next += 1;
        }
        self.stop_progress = Some(progress);
        Ok(())
    }

    fn file(&self, name: &str) -> io::Result<Option<Value>> {
        self.file_bytes(name)?
            .map(|raw| serde_json::from_slice(&raw).map_err(Into::into))
            .transpose()
    }

    fn file_bytes(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        match self.result.join(name).symlink_metadata() {
            Ok(metadata) => ensure(
                metadata.is_file() && metadata.file_attributes() & 0x400 == 0,
                "invalid isolated CUDA event file",
            )?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let file = self.directory.open_file(name).map_err(io::Error::other)?;
        require_single_file_link(&file)?;
        let len = file.metadata()?.len();
        ensure(
            (1..FILE_LIMIT).contains(&len),
            "isolated CUDA event exceeds its bound",
        )?;
        let mut raw = Vec::with_capacity(len as usize);
        file.take(FILE_LIMIT).read_to_end(&mut raw)?;
        ensure(
            raw.len() as u64 == len,
            "isolated CUDA event changed while reading",
        )?;
        Ok(Some(raw))
    }
}

fn timestamp(value: &Value) -> Option<u64> {
    let text = value.as_str()?;
    text.parse::<u64>()
        .ok()
        .filter(|time| *time > 0 && time.to_string() == text)
}

fn stop_progress_stamp(
    record: &Value,
    stage: &str,
    pid: u32,
    previous: u64,
    witnessed: u64,
) -> io::Result<u64> {
    timestamp(&record["qpc_ns"])
        .filter(|at| {
            record["stage"] == stage && record["pid"] == pid && (previous..=witnessed).contains(at)
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "CUDA Stop phase identity or QPC differs",
            )
        })
}

fn verify_read(
    data: &Value,
    prior_stamp: u64,
    now: u64,
    before: u64,
    after: u64,
) -> io::Result<()> {
    let fragment = &data["fragment_read"];
    let clocks = [
        timestamp(&fragment["started_ns"]),
        timestamp(&fragment["finished_ns"]),
        timestamp(&data["kernel_started_ns"]),
        timestamp(&data["kernel_finished_ns"]),
    ];
    let byte_count = data["read_bytes"].as_u64();
    ensure(
        matches!(clocks, [Some(read_start), Some(read_end), Some(kernel_start), Some(kernel_end)]
            if prior_stamp <= read_start && read_start <= read_end && read_end <= kernel_start
            && kernel_start < kernel_end && kernel_end <= now)
            && byte_count.is_some_and(|len| {
                len >= 3072
                    && len % 3072 == 0
                    && after
                        .checked_sub(before)
                        .is_some_and(|actual| actual >= len)
            })
            && fragment["bytes"] == 3072
            && fragment["offset"] == 0
            && fragment["position"] == 0,
        "CUDA file read differs from the trusted process observation",
    )
}

fn record(log: &mut Vec<u8>, event: &str, fields: Value) -> io::Result<()> {
    let fields = serde_json::to_string(&fields)?;
    let line = format!(
        "{{\"{event}\":true,{}\n",
        fields
            .strip_prefix('{')
            .ok_or_else(|| io::Error::other("CUDA observation requires an object"))?
    );
    ensure(
        log.len() + line.len() <= DIAGNOSTIC_LIMIT,
        "CUDA diagnostics exceed the capture limit",
    )?;
    io::stderr().write_all(line.as_bytes())?;
    log.extend_from_slice(line.as_bytes());
    Ok(())
}

fn send(output: &SyncSender<Vec<u8>>, seq: u32, data: Value, started: Instant) -> io::Result<()> {
    let frame = json!({"seq":seq,"role":"evaluate","data":data,
                      "active_ms":started.elapsed().as_nanos().div_ceil(1_000_000)});
    output
        .send(serde_json::to_vec(&frame)?)
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "CUDA frame receiver closed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_progress_requires_the_expected_child_stage_and_clock() -> io::Result<()> {
        let mark = json!({"stage":"loading-observed","pid":42,"qpc_ns":"110"});
        assert_eq!(
            stop_progress_stamp(&mark, "loading-observed", 42, 105, 115)?,
            110
        );
        assert!(stop_progress_stamp(&mark, "computing-observed", 42, 105, 115).is_err());
        assert!(stop_progress_stamp(&mark, "loading-observed", 43, 105, 115).is_err());
        assert!(stop_progress_stamp(&mark, "loading-observed", 42, 111, 115).is_err());
        assert!(stop_progress_stamp(&mark, "loading-observed", 42, 105, 109).is_err());
        Ok(())
    }
    fn publish_event(path: &Path, value: Value) -> io::Result<()> {
        let temporary = path.with_extension("tmp");
        fs::write(&temporary, serde_json::to_vec(&value)?)?;
        fs::rename(temporary, path)
    }

    fn wait_permit(name: &str) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !Path::new(name).is_file() {
            ensure(
                Instant::now() < deadline,
                "offline CUDA mailbox permit timed out",
            )?;
            thread::sleep(POLL);
        }
        Ok(())
    }

    #[test]
    fn offline_cuda_mailbox_child() -> io::Result<()> {
        if std::env::var_os("MT013_OFFLINE_CUDA_MAILBOX_CHILD").as_deref() != Some(OsStr::new("1"))
        {
            return Ok(());
        }
        let pid = std::process::id();
        publish_event(
            Path::new("event-0"),
            json!({"pid":pid,"index":0,"data":{"program_fixture":true}}),
        )?;
        wait_permit("permit-1")?;
        let before = appcontainer::monotonic_ns()?;
        let bytes = fs::read("offline-fixture.fp16")?;
        let after = appcontainer::monotonic_ns()?;
        let first = appcontainer::monotonic_ns()?;
        let digest = lab::digest(&bytes);
        let end = appcontainer::monotonic_ns()?;
        publish_event(
            Path::new("event-1"),
            json!({"pid":pid,"index":1,"data":{
                "program_fixture":true,"read_bytes":bytes.len(),
                "fragment_read":{"position":0,"offset":0,"bytes":bytes.len(),"sha256":digest,
                    "started_ns":before.to_string(),"finished_ns":after.to_string()},
                "kernel_started_ns":first.to_string(),"kernel_finished_ns":end.to_string(),
            }}),
        )?;
        wait_permit("permit-2")?;
        publish_event(
            Path::new("terminal.json"),
            json!({"pid":pid,"steps":1,"frozen":true}),
        )
    }

    #[test]
    #[ignore = "disposable AppContainer for software-only native CUDA mailbox verification"]
    fn native_cuda_mailbox_observes_owned_process_io_and_terminal() -> io::Result<()> {
        let package = std::env::var("MT013_OFFLINE_CUDA_PACKAGE").map_err(io::Error::other)?;
        let result = fragment::package_home(&package)?;
        let image = result.join("cuda-mailbox-fixture.exe");
        ensure(
            !image.try_exists()?,
            "expected a fresh CUDA fixture AppContainer",
        )?;
        fs::copy(std::env::current_exe()?, &image)?;
        let bytes = vec![0; 3072];
        fs::write(result.join("offline-fixture.fp16"), &bytes)?;
        let mut environment = appcontainer::laboratory_environment(&result)?;
        environment.insert("MT013_OFFLINE_CUDA_MAILBOX_CHILD", "1".into());
        let deadline = Instant::now() + Duration::from_secs(8);
        let process = Arc::new(appcontainer::Process::start(appcontainer::Launch {
            package: &package,
            executable: &image,
            working_directory: &result,
            arguments: &[
                OsStr::new("--exact"),
                OsStr::new(
                    "http::compute::physical::pair::short::cuda::tests::offline_cuda_mailbox_child",
                ),
            ],
            environment,
            cpu_percent: 25,
            process_memory: MEMORY,
        })?);
        let pid = process.pid();
        let (observed, consumed) = process.before_resume();
        let observation = Observation {
            process: Arc::clone(&process),
            directory: Directory::open(&result).map_err(io::Error::other)?,
            result,
            rows: 1,
            deadline,
            started: Instant::now(),
            observed,
            bytes: consumed,
            diagnostics: Vec::new(),
            predictions_capture: None,
            stop_progress: None,
        };
        let (control, requests) = mpsc::sync_channel(1);
        let (response, events) = mpsc::sync_channel(1);
        let observer = thread::spawn(move || observation.run(requests, response));
        let read = || -> io::Result<Value> {
            let raw = events
                .recv_timeout(Duration::from_secs(5))
                .map_err(io::Error::other)?;
            Ok(serde_json::from_slice(&raw)?)
        };
        let exchanged: io::Result<()> = (|| {
            assert_eq!(read()?["data"]["pid"], pid);
            control
                .send(br#"{"op":"next","seq":1}"#.to_vec())
                .map_err(io::Error::other)?;
            let row = read()?;
            assert_eq!(
                row["data"]["data"]["fragment_read"]["sha256"],
                lab::digest(&bytes)
            );
            control
                .send(br#"{"op":"next","seq":2}"#.to_vec())
                .map_err(io::Error::other)?;
            let terminal = read()?;
            assert_eq!(terminal["data"]["terminal"]["pid"], pid);
            assert_eq!(terminal["seq"], 2);
            Ok(())
        })();
        drop(control);
        if exchanged.is_err() {
            process.terminate(Instant::now() + Duration::from_secs(3))?;
        }
        let log = observer
            .join()
            .map_err(|_| io::Error::other("offline CUDA observer panicked"))??;
        exchanged?;
        assert!(String::from_utf8_lossy(&log).contains("\"short_cuda_io\":true"));
        assert!(String::from_utf8_lossy(&log).contains("\"short_cuda_job_empty\":true"));
        process.drain(deadline)?;
        Ok(())
    }

    #[test]
    fn observer_rejects_short_counter_delta_and_impossible_ordering() -> io::Result<()> {
        let mut data = json!({"read_bytes":6144,"kernel_started_ns":"14","kernel_finished_ns":"18",
            "fragment_read":{"started_ns":"12","finished_ns":"14","bytes":3072,"position":0,"offset":0}});
        verify_read(&data, 10, 19, 600, 6744)?;
        assert!(verify_read(&data, 10, 19, 600, 6743).is_err());
        assert!(verify_read(&data, 10, 17, 600, 6744).is_err());
        data["fragment_read"]["started_ns"] = json!("10");
        assert!(verify_read(&data, 11, 19, 600, 6744).is_err());
        Ok(())
    }
}
