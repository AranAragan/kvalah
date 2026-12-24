//! One owner-authorized MT01 read. The Desktop relay handles only TLS ciphertext.

use super::*;
use crate::ownership::{
    Lease,
    lab::{self, LabRole},
    lab_traffic,
};
use kvalah_memory_lab::{
    FragmentRead, FragmentReceiver, ReadGrant, ResponsePhase,
    attempt_evidence::{FailureCode, Phase},
    receiver_evidence::RECEIVER_MEMORY_LIMIT_BYTES,
    short_pages::Role,
};
use kvalah_platform::{OwnedProcess, appcontainer};
use kvalah_protocol::hash::sha256_reader;
use kvalah_transport::duplex::WireQuota;
use std::{
    fs::{self, OpenOptions},
    io::{BufRead, Read, Write},
    net::{Shutdown, TcpStream},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread::{self, JoinHandle},
};

const SCOPE: &str = "mt01-fragment";
const CONTEXT: &str = "728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51";
const RECEIVER_IMAGE: &str = "kvalah-memory-lab.exe";
const RECEIVER_WINDOW: Duration = Duration::from_secs(72);
pub(crate) const SANDBOX_WORKER: &str = "--memory-fragment-sandbox-worker";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    pub fragment: ReadGrant,
    pub peer: String,
    pub endpoint: SocketAddrV4,
    pub local_ip: Ipv4Addr,
    pub uuid: String,
    pub package: String,
    pub desktop: String,
    pub helper: String,
    #[serde(default, rename = "python")]
    _historical_launcher: Option<PathBuf>,
    pub denied: [String; 4],
}

fn require(condition: bool, stage: &'static str) -> io::Result<()> {
    condition
        .then_some(())
        .ok_or_else(|| io::Error::other(stage))
}

pub(super) fn digest_file(path: &Path) -> io::Result<String> {
    let details = path.symlink_metadata()?;
    require(
        details.is_file() && details.len() <= 64 << 20,
        "fragment executable metadata",
    )?;
    Ok(lab::digest(&fs::read(path)?))
}

impl Plan {
    pub(super) fn validate(&self) -> io::Result<()> {
        self.fragment.validate()?;
        let suffix = self
            .package
            .strip_prefix("Kvalah.MT01.Rx.")
            .unwrap_or_default();
        require(
            suffix.len() == 32
                && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                && self.endpoint.ip().is_private()
                && (self.endpoint.port() == 45891
                    || (self.endpoint.port() == 47542
                        && match &self.fragment {
                            ReadGrant::Short(_) => true,
                            _ => {
                                self.fragment.planned_role()
                                    == Some(kvalah_memory_lab::short_pages::Role::Rog)
                            }
                        }))
                && self.local_ip.is_private()
                && self.local_ip != *self.endpoint.ip()
                && self.denied.iter().all(|s| Path::new(s).is_absolute()),
            "fragment configuration",
        )?;
        kvalah_transport::parse_certificate_pin(&self.peer).map_err(|_| invalid())?;
        kvalah_transport::parse_certificate_pin(&self.desktop).map_err(|_| invalid())?;
        kvalah_transport::parse_certificate_pin(&self.helper).map_err(|_| invalid())?;
        Ok(())
    }

    pub(super) fn home(&self) -> io::Result<PathBuf> {
        package_home(&self.package)
    }

    pub(super) fn verify_images(&self, home: &Path, leaf: &[u8]) -> io::Result<()> {
        require(
            digest_file(&std::env::current_exe()?)? == self.desktop
                && digest_file(&home.join(RECEIVER_IMAGE))? == self.helper
                && fs::read(home.join("identity.der"))? == leaf,
            "fragment supervisor image or receiver identity",
        )
    }
}

pub(super) fn package_home(package: &str) -> io::Result<PathBuf> {
    let tail = package.strip_prefix("Kvalah.MT01.").unwrap_or_default();
    let suffix = tail.strip_prefix("Rx.").unwrap_or(tail);
    require(
        suffix.len() == 32 && suffix.bytes().all(|value| value.is_ascii_hexdigit()),
        "unrecognized AppContainer package",
    )?;
    let local = std::env::var_os("LOCALAPPDATA").ok_or_else(invalid)?;
    let base = PathBuf::from(local).join("Packages").canonicalize()?;
    let mut home = base.clone();
    let names = [package, "AC", "Temp"];
    for name in names {
        home.push(name);
        let metadata = home.symlink_metadata()?;
        require(
            metadata.is_dir() && metadata.file_attributes() & 0x400 == 0,
            "AppContainer directory is a reparse point or is not a directory",
        )?;
    }
    let actual = home.canonicalize()?;
    let suffix = actual.strip_prefix(&base).map_err(|_| invalid())?;
    let components: Vec<_> = suffix.iter().collect();
    require(
        components.len() == names.len()
            && components.iter().zip(names).all(|(found, expected)| {
                found
                    .to_str()
                    .is_some_and(|found| found.eq_ignore_ascii_case(expected))
            }),
        "unexpected AppContainer directory",
    )?;
    Ok(actual)
}

/// The dedicated worker only launches the approved image with the receiver
/// action. Desktop retains the original owner, traffic reservations and relay.
pub(crate) fn sandbox_worker(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let args: Option<Vec<_>> = args.map(|value| value.into_string().ok()).collect();
    let args = args.ok_or_else(invalid)?;
    let [
        profile,
        scope,
        config,
        generation,
        package,
        image_pin,
        cpu,
        deadline,
    ] = args.as_slice()
    else {
        return Err(invalid());
    };
    let profile = Path::new(profile);
    let cpu: u8 = cpu.parse().map_err(io::Error::other)?;
    let deadline_ns: u64 = deadline.parse().map_err(io::Error::other)?;
    let authorize = || {
        let session = lab::check(profile, config, scope, false)?;
        let policy = crate::ownership::limits::policy(profile, host::platform_default_policy())?;
        require(
            session.generation.to_string() == *generation
                && (1..=25).contains(&cpu)
                && cpu <= policy.cpu_target_pct
                && appcontainer::monotonic_ns()? < deadline_ns,
            "fragment sandbox authority or deadline changed",
        )
    };
    authorize()?;
    let (recipe, consumed) = match scope.as_str() {
        SCOPE => ("fragment.json", "consumed"),
        "mt01-score-short"
        | "mt01-score-short-four"
        | "mt01-score-short-cache-v1"
        | "mt01-score-four" => ("memory.json", "short-network-consumed"),
        _ => return Err(io::Error::other("fragment sandbox scope")),
    };
    require(
        profile.is_absolute() && package.starts_with("Kvalah.MT01.Rx."),
        "fragment sandbox profile",
    )?;
    let dir = Directory::open(profile).map_err(io::Error::other)?;
    require(
        required(&dir, consumed)? == generation.as_bytes()
            && lab::digest(&required(&dir, recipe)?) == *config,
        "fragment sandbox generation was not started by the owner",
    )?;
    let home = package_home(package)?;
    let sandbox = Directory::open(&home).map_err(io::Error::other)?;
    let raw = sandbox
        .read("fragment-receiver.json", 64 * 1024)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let request: FragmentReceiver = serde_json::from_slice(&raw)?;
    request.fragment.validate()?;
    require(
        request.generation == *generation
            && request.protocol == CONTEXT
            && request.denied.iter().all(|path| Path::new(path).is_file())
            && matches!(
                (scope.as_str(), &request.fragment),
                (SCOPE, ReadGrant::Single(_))
                    | (
                        "mt01-score-short" | "mt01-score-short-four",
                        ReadGrant::Short(_)
                    )
                    | ("mt01-score-short-cache-v1", ReadGrant::Qualification(_))
                    | (
                        kvalah_memory_lab::ui_qualification::EXECUTOR_SCOPE,
                        ReadGrant::UiQualification(_)
                    )
                    | ("mt01-score-four", ReadGrant::Campaign(_))
            ),
        "fragment sandbox request differs from the authorized generation",
    )?;
    let image = home.join(RECEIVER_IMAGE);
    // The lock covers the approved bytes through suspended process creation.
    let locked = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(&image)?;
    let metadata = locked.metadata()?;
    require(
        metadata.is_file()
            && metadata.file_attributes() & 0x400 == 0
            && metadata.len() <= 64 << 20
            && sha256_reader(&locked)?.to_string() == *image_pin,
        "fragment sandbox image differs from the authorized digest",
    )?;
    authorize()?;
    let remaining = Duration::from_nanos(
        deadline_ns
            .checked_sub(appcontainer::monotonic_ns()?)
            .ok_or_else(invalid)?,
    );
    require(
        !remaining.is_zero() && remaining <= RECEIVER_WINDOW,
        "fragment sandbox deadline outside the existing window",
    )?;
    let end = Instant::now().checked_add(remaining).ok_or_else(invalid)?;
    sandbox
        .create("fragment-native-started", generation.as_bytes())
        .map_err(io::Error::other)?;
    let child = appcontainer::Process::start_with_standard_pipes(
        appcontainer::Launch {
            package,
            executable: &image,
            working_directory: &home,
            arguments: &[OsStr::new("pull-isolated-fragment")],
            environment: appcontainer::laboratory_environment(&home)?,
            cpu_percent: cpu,
            process_memory: RECEIVER_MEMORY_LIMIT_BYTES,
        },
        deadline_ns,
    )?;
    let pid = child.pid();
    eprintln!(
        "{}",
        json!({
            "appcontainer_launch":true,"pid":pid,"parent":std::process::id(),
            "creation_ticks":child.creation_ticks().to_string(),"binary_sha256":image_pin,
            "appcontainer_sid_sha256":lab::digest(child.sid_bytes()),"capabilities":0,
            "handles":3,"cpu_pct":cpu,"job_member_count":1,"memory_limit_bytes":RECEIVER_MEMORY_LIMIT_BYTES,
            "action":"pull-isolated-fragment","no_child_process_creation":true,"detached":true,
            "generation":generation,"run":request.fragment.run(),"native_receiver_host":true,
            "before_resume_ns":child.before_resume().0,"denial_controls_present":true,
        })
    );
    let (result, drained, exit_observed_ns) = loop {
        match authorize().and_then(|()| child.try_wait()) {
            Ok(Some(exit)) => {
                let exit_observed_ns = appcontainer::monotonic_ns();
                let drained = child.drain(end)?;
                break (
                    require(exit == 0, "isolated receiver failed"),
                    drained,
                    Some(exit_observed_ns?),
                );
            }
            Ok(None) => {
                thread::sleep(
                    Duration::from_millis(20).min(end.saturating_duration_since(Instant::now())),
                );
            }
            Err(error) => {
                let drained = child.terminate(Instant::now() + Duration::from_secs(3))?;
                break (Err(error), drained, None);
            }
        }
    };
    eprintln!(
        "{}",
        json!({
            "appcontainer_terminal":true,"pid":pid,
            "exit":child.try_wait()?.ok_or_else(invalid)?,"job_member_count":drained.members,
            "job_active":0,"job_drained":true,"job_rechecks":drained.rechecks,
            "generation":generation,"run":request.fragment.run(),"native_receiver_host":true,
            "exit_observed_ns":exit_observed_ns,"job_empty_observed_ns":appcontainer::monotonic_ns()?,
        })
    );
    result
}

pub(super) fn command(path: &Path, mode: &OsStr, args: &[OsString]) -> io::Result<()> {
    let authority = lab::traffic_root(path)?;
    let dir = Directory::open(path).map_err(io::Error::other)?;
    let raw = required(&dir, "fragment.json")?;
    let pin = lab::digest(&raw);
    if mode == "--fragment-stop" && args.is_empty() {
        let session = lab::check(path, &pin, SCOPE, true)?;
        match dir.read("revoked", 64).map_err(io::Error::other)? {
            Some(data) => require(data == b"fragment", "fragment Stop marker")?,
            None => dir
                .create("revoked", b"fragment")
                .map_err(io::Error::other)?,
        }
        println!(
            "{}",
            json!({"fragment_stop":true,"generation":session.generation.to_string()})
        );
        return Ok(());
    }

    base_enabled(path)?;
    let plan: Plan = serde_json::from_slice(&raw)?;
    plan.validate()?;
    require(
        matches!(plan.fragment, ReadGrant::Single(_)),
        "short read belongs to the page supervisor",
    )?;
    let leaf = required(&dir, "leaf.der")?;
    let home = plan.home()?;
    plan.verify_images(&home, &leaf)?;
    if mode == "--fragment-consent" {
        return lab::enroll(path, &pin, SCOPE, args, host::platform_default_policy());
    }
    let check_only = mode == "--fragment-check";
    require(
        (check_only || mode == "--fragment-receive") && args.is_empty(),
        "fragment command",
    )?;
    require(
        dir.read("consumed", 64)
            .map_err(io::Error::other)?
            .is_none()
            && !home
                .join(format!("received-{}", plan.fragment.run()))
                .try_exists()?,
        "consumed consent or nonempty receive location",
    )?;
    let session = lab::check(path, &pin, SCOPE, false)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| invalid())?;
    let remaining = session.expires.saturating_sub(now.as_secs());
    require((5..=120).contains(&remaining), "fragment consent deadline")?;
    let deadline = Instant::now() + Duration::from_secs(remaining.min(65) - 1);
    let mut monitor = Monitor::new(path, &plan.uuid, true)?;
    monitor.coexist = super::super::coexist::Runtime::new(&session, &pin)?;
    let policy = monitor.governor.policy();
    require(
        policy.cpu_target_pct > 0
            && policy.cpu_target_pct <= 25
            && policy.gpu_target_pct <= 25
            && monitor.governor.remaining_wall_ms() > 90_000,
        "fragment policy capacity",
    )?;
    let available = monitor
        .governor
        .traffic_remaining(Some(kvalah_governor::Network::Lan));
    let revision = policy.revision;
    let cpu = policy.cpu_target_pct;
    let operation = format!("fragment/{:016x}", session.generation);
    let window = kvalah_memory_lab::planned_wire_window(2)?;
    let mut check = |role| {
        require(Instant::now() < deadline, "fragment absolute deadline")?;
        require(
            lab::digest(&required(&dir, "fragment.json")?) == pin,
            "fragment route changed",
        )?;
        let current = lab::check(path, &pin, SCOPE, false)?;
        let policy = crate::ownership::limits::policy(path, host::platform_default_policy())?;
        require(
            current.generation == session.generation
                && current.expires == session.expires
                && current.active == session.active
                && policy.revision == revision,
            "fragment consent or policy changed",
        )?;
        monitor.cache_gate(role)
    };
    check(LabRole::Preflight)?;
    check(LabRole::Read)?;
    lab_traffic::check_available(&authority, &operation, available, window)?;
    if check_only {
        println!(
            "{}",
            json!({"fragment_preflight":true,"wire_window":window,
            "generation":session.generation.to_string(),"run":plan.fragment.run()})
        );
        return Ok(());
    }

    let mut lease = Lease::take(path, Workload::ModelTransfer)?;
    // The parent process dying is insufficient proof that every pipe peer has exited.
    if let Err(error) = lease.require_transfer_drain() {
        lease.quiesced()?;
        return Err(error);
    }
    let setup = (|| {
        check(LabRole::Preflight)?;
        dir.create("consumed", session.generation.to_string().as_bytes())
            .map_err(io::Error::other)?;
        lease.start_meter()?;
        lab_traffic::reserve_exact(&authority, available, &[(&operation, window)])
    })();
    if let Err(error) = setup {
        lease.quiesced()?;
        return Err(error);
    }

    let wire = WireQuota::new(window)?;
    let result = supervise(
        &plan,
        &home,
        &leaf,
        Ticket {
            profile: path,
            scope: SCOPE,
            config: &pin,
            generation: &session.generation.to_string(),
            provider: plan.fragment.planned_role(),
            cpu,
            deadline,
        },
        wire.clone(),
        &mut check,
        Start::Operator,
    )?;
    let (rx, tx) = wire.traffic();
    let settlement = lab_traffic::finish(
        &authority,
        &operation,
        rx.checked_add(tx).ok_or_else(invalid)?,
    );
    println!(
        "{}",
        json!({"fragment_wire":true, "run":plan.fragment.run(), "wire_rx":rx,"wire_tx":tx,
        "wire_budget":window,"settled":settlement.is_ok(),"generation":session.generation.to_string(),
        "tree_empty":true})
    );
    settlement?;
    lease.quiesced()?;
    result?;
    check(LabRole::Preflight)?;
    dir.create("terminal", session.generation.to_string().as_bytes())
        .map_err(io::Error::other)
}

#[derive(Default)]
struct Events {
    launcher: Option<Value>,
    ready: Option<Value>,
    terminal: Option<Value>,
    witness: Option<FragmentRead>,
    response_progress: Option<u64>,
    response_qpc: Option<u64>,
    response_phase: Option<ResponsePhase>,
    transcript: Vec<Value>,
}

impl Events {
    fn record(
        &mut self,
        value: Value,
        leaf: &[u8],
        start: Start,
        plan: &Plan,
        generation: &str,
        provider: Option<Role>,
    ) -> io::Result<()> {
        if value.get("fragment_response_progress").is_some() {
            let launch = self.launcher.as_ref().ok_or_else(invalid)?;
            let ready = self.ready.as_ref().ok_or_else(invalid)?;
            let run = plan.fragment.run();
            let observed = value["elapsed_ns"].as_u64().ok_or_else(invalid)?;
            let bytes = value["application_bytes"].as_u64().ok_or_else(invalid)?;
            let received_qpc = appcontainer::monotonic_ns()?;
            let qpc = value["qpc_ns"].as_u64();
            require(
                self.response_phase.is_none() || self.response_qpc.is_some() == qpc.is_some(),
                "fragment receiver mixed response clock formats",
            )?;
            if !value["qpc_ns"].is_null() || self.response_qpc.is_some() {
                let at = qpc.ok_or_else(invalid)?;
                let earliest = ready["ready_qpc_ns"].as_u64().ok_or_else(invalid)?;
                require(
                    earliest <= at
                        && at <= received_qpc
                        && self.response_qpc.is_none_or(|prior| prior <= at),
                    "fragment response QPC differs from the supervised receiver lifetime",
                )?;
            }
            let phase = ResponsePhase::advance(
                self.response_phase,
                value["fragment_response_progress"]
                    .as_str()
                    .unwrap_or_default(),
                bytes,
            )?;
            require(
                value["pid"] == launch["pid"]
                    && value["pid"] == ready["pid"]
                    && value["run"] == run
                    && ready["run"] == run
                    && value["generation"] == generation
                    && value["sequence"] == 0
                    && self
                        .response_progress
                        .is_none_or(|previous| previous <= observed),
                "fragment response phase differs from the supervised read",
            )?;
            self.response_phase = Some(phase);
            self.response_progress = Some(observed);
            self.response_qpc = qpc;
            eprintln!(
                "{}",
                json!({
                    "event":crate::memory_evidence::FRAGMENT_RESPONSE_OBSERVATION,
                    "provider":provider,
                    "generation":generation,"run":run,"observation":value,
                    "boot_ms":kvalah_platform::kernel_uptime_ms(),
                    "supervisor_received_qpc_ns":received_qpc,
                }),
            );
            return Ok(());
        }
        start.event(&value);
        self.transcript.push(value.clone());
        if value.get("appcontainer_launch") == Some(&Value::Bool(true)) {
            require(self.launcher.is_none(), "duplicate fragment launch")?;
            self.launcher = Some(value);
        } else if value.get("fragment_receiver_ready") == Some(&Value::Bool(true)) {
            require(self.ready.is_none(), "duplicate fragment readiness")?;
            self.ready = Some(value);
        } else if value.get("appcontainer_terminal") == Some(&Value::Bool(true)) {
            require(self.terminal.is_none(), "duplicate fragment terminal")?;
            self.terminal = Some(value);
        } else if value.get("fragment_read").is_some() {
            require(self.witness.is_none(), "duplicate fragment receipt")?;
            self.witness = Some(kvalah_memory_lab::verify_fragment_read(
                leaf,
                &serde_json::to_vec(&value)?,
            )?);
        }
        Ok(())
    }

    fn isolated(
        &self,
        plan: &Plan,
        launcher_pid: u32,
        leaf: &[u8],
        generation: &str,
    ) -> io::Result<bool> {
        let (Some(launcher), Some(ready)) = (&self.launcher, &self.ready) else {
            return Ok(false);
        };
        require(
            launcher["parent"].as_u64() == Some(u64::from(launcher_pid))
                && launcher["pid"].as_u64().is_some_and(|id| id > 0)
                && launcher["pid"] == ready["pid"]
                && launcher["generation"] == generation
                && launcher["run"] == plan.fragment.run()
                && launcher["native_receiver_host"] == true
                && launcher["action"] == "pull-isolated-fragment"
                && launcher["before_resume_ns"]
                    .as_u64()
                    .is_some_and(|ns| ns > 0)
                && launcher["capabilities"] == 0
                && launcher["handles"] == 3
                && launcher["job_member_count"] == 1
                && launcher["no_child_process_creation"] == true
                && launcher["denial_controls_present"] == true
                && launcher["binary_sha256"] == plan.helper
                && ready["identity"] == lab::digest(leaf)
                && ready["run"] == plan.fragment.run()
                && ready["generation"] == generation
                && ready["denials"].as_array().is_some_and(|rows| {
                    rows.len() == 4
                        && rows
                            .iter()
                            .all(|row| row["source"] == "win32" && row["code"] == 5)
                }),
            "unconfirmed fragment isolation",
        )?;
        Ok(true)
    }
}

struct Relay {
    socket: TcpStream,
    stopped: Arc<AtomicBool>,
    workers: [JoinHandle<io::Result<()>>; 2],
}

impl Relay {
    fn start(
        plan: &Plan,
        generation: &str,
        wire: Arc<WireQuota>,
        mut input: std::process::ChildStdin,
        mut output: std::process::ChildStdout,
        start: Start,
    ) -> io::Result<Self> {
        let attempt = Instant::now();
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|value| u64::try_from(value.as_millis()).ok());
        let run = plan.fragment.run();
        let role = plan.fragment.planned_role();
        start.event(
            &json!({"fragment_tcp_attempt":1,"run":run,"generation":generation,
            "planned_role":role,"at_ms":wall,"expected_source":plan.local_ip}),
        );
        let address = plan.endpoint.into();
        let socket = match TcpStream::connect_timeout(&address, Duration::from_secs(3)) {
            Ok(socket) => socket,
            Err(error) => {
                let (rx, tx) = wire.traffic();
                start.event(
                    &json!({"fragment_tcp_failed":true,"run":run,"generation":generation,
                    "planned_role":role,"elapsed_ms":attempt.elapsed().as_millis(),
                    "kind":format!("{:?}",error.kind()),"os_error":error.raw_os_error(),
                    "wire_rx":rx,"wire_tx":tx}),
                );
                return Err(error);
            }
        };
        let source = socket.local_addr()?.ip();
        let source_matches = socket.peer_addr()? == address && source == plan.local_ip;
        start.event(
            &json!({"fragment_tcp_connected":source_matches,"run":run,"generation":generation,
            "planned_role":role,"elapsed_ms":attempt.elapsed().as_millis(),"source":source}),
        );
        require(
            source_matches,
            "unexpected fragment TCP peer or source interface",
        )?;
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(Duration::from_millis(200)))?;
        socket.set_write_timeout(Some(Duration::from_millis(200)))?;
        let (mut reader, mut writer) = (socket.try_clone()?, socket.try_clone()?);
        let stopped = Arc::new(AtomicBool::new(false));
        let (stop_read, stop_write) = (stopped.clone(), stopped.clone());
        let outbound = wire.clone();
        let rx = thread::spawn(move || {
            let mut buffer = [0; 8192];
            while !stop_read.load(Ordering::Acquire) {
                match wire.read_wire(&mut reader, &mut buffer) {
                    Ok(0) => break,
                    Ok(n) => input.write_all(&buffer[..n])?,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        });
        let tx = thread::spawn(move || {
            let mut buffer = [0; 8192];
            while !stop_write.load(Ordering::Acquire) {
                let n = output.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                let mut sent = 0;
                while sent < n {
                    require(
                        !stop_write.load(Ordering::Acquire),
                        "fragment socket cancelled",
                    )?;
                    let bytes = outbound.write_wire(&mut writer, &buffer[sent..n])?;
                    require(bytes != 0, "empty fragment socket write")?;
                    sent += bytes;
                }
            }
            let _ = writer.shutdown(Shutdown::Write);
            Ok(())
        });
        Ok(Self {
            socket,
            stopped,
            workers: [rx, tx],
        })
    }

    fn stop(self) -> io::Result<io::Result<()>> {
        self.stopped.store(true, Ordering::Release);
        let _ = self.socket.shutdown(Shutdown::Both);
        let mut result = Ok(());
        let mut panicked = false;
        for worker in self.workers {
            match worker.join() {
                Ok(ended) => result = result.and(ended),
                Err(_) => panicked = true,
            }
        }
        require(!panicked, "fragment relay thread panicked")?;
        Ok(result)
    }
}

/// Operational errors are returned inside the result only once the real tree and both
/// pumps are drained. An outer error leaves the lease and byte reservation fenced.
#[derive(Clone, Copy)]
pub(super) enum Start {
    Operator,
    Page,
    CheckOnly,
}

impl Start {
    fn event(self, value: &Value) {
        match self {
            Self::Operator => println!("{value}"),
            Self::Page | Self::CheckOnly => eprintln!("{value}"),
        }
    }
}

pub(super) struct Ticket<'a> {
    pub profile: &'a Path,
    pub scope: &'a str,
    pub config: &'a str,
    pub generation: &'a str,
    pub provider: Option<Role>,
    pub cpu: u8,
    pub deadline: Instant,
}

pub(super) fn supervise(
    plan: &Plan,
    home: &Path,
    leaf: &[u8],
    ticket: Ticket<'_>,
    wire: Arc<WireQuota>,
    check: &mut impl FnMut(LabRole) -> io::Result<()>,
    start: Start,
) -> io::Result<io::Result<Vec<Value>>> {
    let Ticket {
        profile,
        scope,
        config: config_pin,
        generation,
        provider,
        cpu,
        deadline,
    } = ticket;
    require(
        plan.fragment
            .planned_role()
            .is_none_or(|expected| provider == Some(expected)),
        "fragment receiver provider differs from the bound route",
    )?;
    let request = FragmentReceiver {
        target: plan.endpoint,
        peer: plan.peer.clone(),
        identity: lab::digest(leaf),
        protocol: CONTEXT.into(),
        generation: generation.into(),
        fragment: plan.fragment.clone(),
        denied: plan.denied.clone(),
    };
    let config = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(home.join("fragment-receiver.json"))?;
        file.write_all(&serde_json::to_vec(&request)?)?;
        file.sync_all()
    })();
    if let Err(error) = config {
        return Ok(Err(error));
    }
    if let Err(error) = check(LabRole::Read).and_then(|_| plan.verify_images(home, leaf)) {
        return Ok(Err(error));
    }
    let worker_now = appcontainer::monotonic_ns()?;
    let window = deadline
        .saturating_duration_since(Instant::now())
        .min(RECEIVER_WINDOW);
    if window.is_zero() {
        return Ok(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "fragment supervisor deadline",
        )));
    }
    let worker_deadline = worker_now
        .checked_add(u64::try_from(window.as_nanos()).map_err(io::Error::other)?)
        .ok_or_else(invalid)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(SANDBOX_WORKER)
        .arg(profile)
        .args([
            scope,
            config_pin,
            generation,
            &plan.package,
            &plan.helper,
            &cpu.to_string(),
            &worker_deadline.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut process = OwnedProcess::spawn(command)?;
    let pid = process.id().ok_or_else(invalid)?;
    let (input, output, log) = process.take_pipes()?;
    let mut pipes = Some((input, output));
    let mut bridged = None;
    let (sender, events) = mpsc::channel();
    let diagnostic_limit = if matches!(
        plan.fragment,
        ReadGrant::Campaign(_) | ReadGrant::UiQualification(_)
    ) {
        (plan.fragment.reads().len() as u64 + 16) * 1024
    } else {
        32_768
    };
    let reader = thread::spawn(move || {
        for line in BufReader::new(log.take(diagnostic_limit)).lines() {
            let value = line.map(|line| {
                serde_json::from_str::<Value>(&line)
                    .unwrap_or_else(|_| json!({"fragment_child_diagnostic":line}))
            });
            if sender.send(value).is_err() {
                break;
            }
        }
    });
    let mut facts = Events::default();
    let started = Instant::now();
    let mut sequence = 0_u64;
    let mut note_failure = |phase: Phase, code: FailureCode, error: &io::Error| {
        // These observations contain no addresses or fragment material.
        if let Some(role) = provider {
            eprintln!(
                "{}",
                json!({
                    "event":"mt013-failure",
                    "run":plan.fragment.run(),
                    "generation":generation,
                    "role":role,
                    "phase":phase,
                    "code":code,
                    "pid":pid,
                    "sequence":sequence,
                    "mono_ns":started.elapsed().as_nanos().to_string(),
                    "boot_ms":kvalah_platform::kernel_uptime_ms(),
                    "error_kind":format!("{:?}",error.kind()),
                    "os_error":error.raw_os_error(),
                }),
            );
            sequence += 1;
        }
    };
    let result: io::Result<()> = (|| {
        loop {
            check(LabRole::Read)?;
            if let Some(status) = process.try_wait()? {
                if !status.success() {
                    let error = io::Error::other("isolated fragment child failed");
                    note_failure(
                        Phase::FragmentDelivery,
                        FailureCode::FragmentChildFailed,
                        &error,
                    );
                    return Err(error);
                }
                break;
            }
            if let Ok(value) = events.recv_timeout(Duration::from_millis(40)) {
                facts.record(value?, leaf, start, plan, generation, provider)?;
            }
            if bridged.is_none() && facts.isolated(plan, pid, leaf, generation)? {
                start.event(&json!({"fragment_ready_to_connect":true, "run":plan.fragment.run()}));
                match start {
                    Start::Operator => {
                        io::stdout().flush()?;
                        wait_for_start(deadline, check)?;
                    }
                    Start::Page => (),
                    Start::CheckOnly => {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "stopped at verified receiver readiness",
                        ));
                    }
                }
                check(LabRole::Read)?;
                let (input, output) = pipes.take().ok_or_else(invalid)?;
                match Relay::start(plan, generation, wire.clone(), input, output, start) {
                    Ok(relay) => bridged = Some(relay),
                    Err(error) => {
                        let code = if error.kind() == io::ErrorKind::TimedOut {
                            FailureCode::TcpConnectTimeout
                        } else {
                            FailureCode::TcpConnectFailed
                        };
                        note_failure(Phase::FragmentConnect, code, &error);
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    })();
    let tree = process.try_wait().and_then(|exit| {
        if exit.is_some() {
            process.drain_after_exit(Duration::from_secs(5)).map(|_| ())
        } else {
            let ended = process.terminate()?;
            require(
                ended.is_some(),
                "fragment child Job termination not observed",
            )
        }
    });
    if let Err(error) = tree {
        note_failure(Phase::Release, FailureCode::CleanupFailed, &error);
        return Err(error);
    }
    drop(pipes);
    let relay = match bridged {
        Some(relay) => match relay.stop() {
            Ok(result) => result,
            Err(error) => {
                note_failure(Phase::Release, FailureCode::CleanupFailed, &error);
                return Err(error);
            }
        },
        None => Ok(()),
    };
    if let Err(error) = &relay {
        note_failure(
            Phase::FragmentDelivery,
            FailureCode::FragmentRelayFailed,
            error,
        );
    }
    reader
        .join()
        .map_err(|_| io::Error::other("fragment diagnostics thread panicked"))?;
    let terminal = (|| {
        for row in events.try_iter() {
            facts.record(row?, leaf, start, plan, generation, provider)?;
        }
        result?;
        relay?;
        require(
            facts.isolated(plan, pid, leaf, generation)?,
            "fragment receiver proof missing",
        )?;
        let witness = facts.witness.ok_or_else(invalid)?;
        let first = plan.fragment.reads().first().ok_or_else(invalid)?;
        witness.verify_first_store_read(first)?;
        let launch = facts.launcher.ok_or_else(invalid)?;
        let ready = facts.ready.ok_or_else(invalid)?;
        let terminal = facts.terminal.ok_or_else(invalid)?;
        let read = witness.first_store_read().ok_or_else(invalid)?;
        let resume_ns = launch["before_resume_ns"].as_u64().ok_or_else(invalid)?;
        let ready_ns = ready["ready_qpc_ns"].as_u64().ok_or_else(invalid)?;
        require(
            resume_ns <= ready_ns
                && ready_ns <= read.started_ns
                && ready["denials"] == json!(witness.denials),
            "fragment receiver readiness or denial evidence conflicts with the signed read",
        )?;
        read.verify_qpc_lifetime(
            resume_ns,
            terminal["exit_observed_ns"].as_u64().ok_or_else(invalid)?,
            terminal["job_empty_observed_ns"]
                .as_u64()
                .ok_or_else(invalid)?,
        )?;
        require(
            terminal["pid"] == launch["pid"]
                && terminal["generation"] == generation
                && terminal["run"] == plan.fragment.run()
                && terminal["native_receiver_host"] == true
                && terminal["exit"] == 0
                && terminal["job_active"] == 0
                && terminal["job_drained"] == true
                && launch["pid"].as_u64() == Some(u64::from(witness.pid))
                && witness.run == plan.fragment.run()
                && witness.object == plan.fragment.subject()?
                && match &plan.fragment {
                    ReadGrant::Short(_) => {
                        witness.objects.as_deref() == Some(plan.fragment.reads())
                    }
                    _ => witness.objects.is_none(),
                }
                && witness.generation == generation
                && witness.protocol == CONTEXT
                && witness.peer == plan.peer
                && witness.bytes == 3072 * plan.fragment.reads().len()
                && (witness.rx, witness.tx) == wire.traffic(),
            "fragment receipt, wire tally or terminal mismatch",
        )?;
        if let Some(role) = plan.fragment.planned_role() {
            eprintln!(
                "{}",
                json!({
                    "event":"mt013-isolation-observation","role":"read-helper","provider":role,
                    "generation":generation,"run":plan.fragment.run(),"pid":witness.pid,
                    "parent_pid":pid,"peer_pin":plan.peer,"image":plan.helper,
                    "launch":launch,"terminal":terminal,"access_denials":witness.denials,
                    "store_read":witness.first_store_read(),
                    "receiver_cert_sha256":lab::digest(leaf),
                    "local_job_empty":true,
                    "boot_ms":kvalah_platform::kernel_uptime_ms(),
                }),
            );
        }
        Ok(facts.transcript)
    })();
    Ok(terminal)
}

fn wait_for_start(
    deadline: Instant,
    check: &mut impl FnMut(LabRole) -> io::Result<()>,
) -> io::Result<()> {
    let (send, input): (_, Receiver<io::Result<String>>) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut command = String::new();
        let result = BufReader::new(io::stdin().take(6))
            .read_line(&mut command)
            .map(|_| command);
        let _ = send.send(result);
    });
    loop {
        require(Instant::now() < deadline, "fragment start deadline")?;
        check(LabRole::Read)?;
        match input.recv_timeout(Duration::from_millis(100)) {
            Ok(command) => {
                return require(command? == "start\n", "fragment launcher start refused");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(invalid()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}
