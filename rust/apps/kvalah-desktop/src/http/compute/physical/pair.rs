//! Operator-enrolled preview. Local configuration is never read from a network frame.
#[cfg(feature = "memory-transfer-lab")]
mod cache;
mod engine02;
#[cfg(all(windows, feature = "memory-transfer-lab"))]
mod fragment;
#[cfg(all(windows, feature = "memory-transfer-lab"))]
pub(crate) use fragment::{SANDBOX_WORKER, sandbox_worker as fragment_sandbox_worker};
#[cfg(all(windows, feature = "memory-transfer-lab"))]
mod memory;
#[cfg(all(windows, feature = "memory-transfer-lab"))]
mod short;
use super::*;
use crate::ownership::lab::engine as lab;
use kvalah_coordinator::paired::{self, Job, Node};
use kvalah_storage::Directory;
use kvalah_transport::duplex::Pair;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    net::{Ipv4Addr, SocketAddrV4},
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    job: Job,
    python: PathBuf,
    model: PathBuf,
    uuid: String,
    coordinator: bool,
    rendezvous: bool,
    endpoint: SocketAddrV4,
    worker: Ipv4Addr,
    pin: String,
    layer_us: u64,
    #[serde(default)]
    members: Vec<String>,
    #[serde(default)]
    holdout: bool,
    #[serde(default)]
    apple_suffix: bool,
    #[serde(default)]
    third: Option<SocketAddrV4>,
}
fn required(d: &Directory, name: &str) -> io::Result<Vec<u8>> {
    d.read(name, 16384)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)
}
fn base_enabled(path: &Path) -> io::Result<()> {
    if path.join("revoked").try_exists()? || std::env::var_os("KVALAH_LAB_AUTHORITY_DIR").is_none()
    {
        return Err(invalid());
    }
    Ok(())
}
fn scope(cfg: &Enrollment) -> &'static str {
    if cfg.holdout {
        "evaluation"
    } else if cfg.job.queue01() {
        "queue"
    } else if cfg.job.prompt == "engine01-export" {
        "export"
    } else {
        "train"
    }
}
pub(super) fn enabled(path: &Path) -> io::Result<()> {
    base_enabled(path)?;
    let d = Directory::open(path).map_err(io::Error::other)?;
    if let Some(raw) = d.read("engine02.json", 16384).map_err(io::Error::other)? {
        return engine02::active(path, &raw);
    }
    let raw = required(&d, "pair.json")?;
    let cfg: Enrollment = serde_json::from_slice(&raw)?;
    if cfg.job.engine01()
        || cfg.job.queue01()
        || d.read("engine-consent-v2.json", 2048)
            .map_err(io::Error::other)?
            .is_some()
    {
        lab::check(path, &lab::digest(&raw), scope(&cfg), false)?;
    }
    Ok(())
}
struct Stage {
    verified_stage: Option<String>,
    first_envelope: Option<Vec<u8>>,
    process: Child,
    input: Option<ChildStdin>,
    reader: BufReader<ChildStdout>,
    key: Option<Vec<u8>>,
    session: Value,
    seq: u64,
    role: String,
    log: File,
}
impl Stage {
    fn spawn(path: &Path, role: &str, cut: u64) -> io::Result<Self> {
        let mut process = Command::new(std::env::current_exe()?)
            .arg(path)
            .arg(if cfg!(windows) {
                "--pair-guardian"
            } else {
                "--pair-compute"
            })
            .arg(role)
            .arg(cut.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = process.stdin.take().ok_or_else(invalid)?;
        let reader = BufReader::new(process.stdout.take().ok_or_else(invalid)?);
        let log = File::create_new(path.join(format!(
            "stage-{}-{}.ndjson",
            role,
            getrandom::u64().map_err(|_| invalid())?
        )))?;
        Ok(Self {
            process,
            input: Some(input),
            reader,
            verified_stage: None,
            first_envelope: None,
            key: None,
            session: Value::Null,
            seq: 0,
            role: role.to_owned(),
            log,
        })
    }
    fn write(&mut self, mut req: Value) -> io::Result<()> {
        req["seq"] = json!(self.seq);
        req["session"] = self.session.clone();
        let input = self.input.as_mut().ok_or_else(invalid)?;
        writeln!(input, "{req}")?;
        input.flush()
    }
    fn read(&mut self) -> io::Result<Value> {
        let mut line = vec![];
        self.reader
            .by_ref()
            .take((2 * LIMIT + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if line.len() > 2 * LIMIT || !line.ends_with(b"\n") {
            return Err(io::Error::other("stage closed without signed result"));
        }
        let mut v: Value = serde_json::from_slice(&line)?;
        let field = |k: &str| {
            STANDARD
                .decode(v[k].as_str().ok_or_else(invalid)?)
                .map_err(|_| invalid())
        };
        let key = field("key")?;
        let raw = field("receipt")?;
        UnparsedPublicKey::new(&ED25519, &key)
            .verify(&raw, &field("signature")?)
            .map_err(|_| invalid())?;
        let mut receipt: Value = serde_json::from_slice(&raw)?;
        if self.seq == 0 {
            self.session = receipt["session"].clone();
            self.key = Some(key.clone())
        }
        if self.key.as_ref() != Some(&key)
            || !self.session.is_string()
            || self.session != receipt["session"]
            || receipt["payload"]["seq"] != self.seq
            || receipt["payload"]["role"] != self.role
        {
            return Err(invalid());
        }
        let mut result = receipt["payload"]["result"].take();
        if !result.is_object() {
            return Err(invalid());
        }
        // Only step digests are part of the signed log. The supervisor
        // checks the transient bytes against those digests before use.
        if result.get("_steps").is_some() {
            return Err(invalid());
        }
        let local = v.as_object_mut().ok_or_else(invalid)?.remove("local_steps");
        if let Some(steps) = local {
            let count = steps.as_array().ok_or_else(invalid)?.len();
            if count != 0 {
                if count != 4
                    || self.role != "train"
                    || result["engine"].as_array().is_none_or(|a| a.len() != 4)
                {
                    return Err(invalid());
                }
                result["_steps"] = steps;
            }
            writeln!(self.log, "{v}")?;
        } else {
            self.log.write_all(&line)?;
        }
        // Preserve the digest of the bytes actually verified. A round trip
        // through a JSON number can change their representation.
        self.verified_stage = Some(lab::digest(&raw));
        if self.seq == 0 && self.role == "train" && cfg!(feature = "lab-engine") {
            self.first_envelope = Some(line);
        }
        result["_sample"] = receipt;
        self.seq += 1;
        Ok(result)
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        drop(self.input.take());
        // Keep the independent guardian alive to drain its exact Windows job.
        let _ = self.process.wait();
    }
}
struct Local<'a> {
    path: &'a Path,
    stage: Option<Stage>,
    enrollment: &'a [u8],
    engine: bool,
    backend: Option<String>,
}
impl Node for Local<'_> {
    fn call(&mut self, req: Value) -> io::Result<Value> {
        enabled(self.path)?;
        let directory = Directory::open(self.path).map_err(io::Error::other)?;
        if required(&directory, "pair.json")? != self.enrollment {
            return Err(io::Error::other("enrollment changed"));
        }
        let req_op = req["op"].clone();
        match req["op"].as_str().ok_or_else(invalid)? {
            "start" if self.stage.is_none() => {
                self.stage = Some(Stage::spawn(
                    self.path,
                    req["role"].as_str().ok_or_else(invalid)?,
                    req["cut"].as_u64().ok_or_else(invalid)?,
                )?);
            }
            "stop" => {
                if let Some(mut s) = self.stage.take() {
                    s.write(json!({"op":"close"}))?;
                    drop(s.input.take());
                    if !s.process.wait()?.success() {
                        return Err(invalid());
                    }
                }
                if self.backend.is_some() {
                    directory
                        .replace(
                            "progress.json",
                            &serde_json::to_vec(&json!({"op":"stop","backend":self.backend}))?,
                        )
                        .map_err(io::Error::other)?;
                }
                return Ok(json!({"stopped":true}));
            }
            "decode" | "encode" | "clear" | "init" | "step" | "update" | "measure"
            | "reset_round" | "grade" | "probe" | "fit" | "score" | "attach" | "reload" => {
                self.stage.as_mut().ok_or_else(invalid)?.write(req)?
            }
            _ => return Err(invalid()),
        }
        let res = self.stage.as_mut().ok_or_else(invalid)?.read()?;
        if self.engine && req_op == "start" {
            self.backend = res["backend"]
                .as_str()
                .filter(|b| matches!(*b, "CUDA" | "MLX"))
                .map(str::to_owned);
        }
        let mut progress = json!({"op":req_op,"step":res["step"],"round":res["round"],"loss":res["loss"],"offset":res["offset"],
   "gpu":res["_sample"]["utilization_pct"],"free":res["_sample"]["free_bytes"],"kv":res["kv_bytes"]});
        if self.engine {
            progress["backend"] = json!(self.backend);
        }
        Directory::open(self.path)
            .and_then(|d| d.replace("progress.json", &serde_json::to_vec(&progress).unwrap()))
            .map_err(io::Error::other)?;
        Ok(res)
    }
}
// A pending request holds the profile lock only. No network, process
// reservation, GPU work or pre-authorized result survives a change in enrollment.
fn await_admission(path: &Path, d: &Directory, cfg: &Enrollment, record: &[u8]) -> io::Result<()> {
    let mut monitor = Monitor::new(path, &cfg.uuid, true)?;
    monitor.paired_profile = true;
    let start = Instant::now();
    let mut waited = false;
    loop {
        enabled(path)?;
        if required(d, "pair.json")? != record {
            return Err(invalid());
        }
        if monitor.ready(true)? {
            break;
        }
        let Some(left) = 900u64
            .checked_sub(start.elapsed().as_secs())
            .filter(|t| *t > 0)
        else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "idle admission timeout",
            ));
        };
        if !waited || left % 5 == 0 {
            d.replace(
                "admission.json",
                &serde_json::to_vec(
                    &json!({"waiting":true,"reason":"UserActive","remaining_s":left}),
                )?,
            )
            .map_err(io::Error::other)?;
        }
        waited = true;
        std::thread::sleep(Duration::from_secs(1));
    }
    enabled(path)?;
    let mut monitor = Monitor::new(path, &cfg.uuid, true)?;
    monitor.paired_profile = true;
    monitor.check(true)?;
    d.replace("admission.json", b"null")
        .map_err(io::Error::other)?;
    Ok(())
}

fn member(cfg: &Enrollment, id: &str) -> io::Result<usize> {
    let n = cfg.members.len();
    let index = cfg
        .members
        .iter()
        .position(|p| p == id)
        .ok_or_else(invalid)?;
    if cfg.job.cohort_size() != Some(n)
        || cfg.coordinator != (index == 0)
        || (index == 2
            || index == 1
                && n == 2
                && (matches!(cfg.job.task.as_str(), "queue01-2m" | "engine01-2m")
                    || cfg.job.prompt.starts_with("perf-") && cfg.job.prompt.ends_with("-mac")))
            != cfg!(target_os = "macos")
        || cfg.third.is_some() != (index == 0 && n == 3)
        || cfg.members.iter().enumerate().any(|(i, p)| {
            p.len() != 64
                || !p
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                || cfg.members[..i].contains(p)
        })
        || (n > 1 && cfg.pin != cfg.members[usize::from(index == 0)])
        || (index == 2 && cfg.rendezvous && !cfg.job.queue01())
    {
        return Err(invalid());
    }
    Ok(index)
}
fn cohort(
    path: &Path,
    d: &Directory,
    cfg: &Enrollment,
    certificate: &[u8],
    id: &str,
    local: &mut Local<'_>,
) -> io::Result<Value> {
    let index = member(cfg, id)?;
    if cfg.job.queue01() {
        use paired::queue01::{Fleet, coordinate, serve};
        let enrollment = local.enrollment;
        let connect = |slot: usize| {
            enabled(path)?;
            if slot == 0
                || slot >= cfg.members.len()
                || (index != 0 && slot != index)
                || required(d, "pair.json")? != enrollment
            {
                return Err(invalid());
            }
            let apple = slot == 2 || cfg.job.task == "queue01-2m";
            let endpoint = if index == 0 && slot == 2 {
                cfg.third.ok_or_else(invalid)?
            } else {
                cfg.endpoint
            };
            // Both peers initiate outbound connections to the enrolled owner's
            // passive rendezvous. TLS roles do not assign application authority.
            let server = (index == 0) != apple;
            Pair::open(
                endpoint,
                server.then_some(cfg.worker),
                server,
                certificate.to_vec(),
                required(d, "key.der")?,
                &cfg.members[if index == 0 { slot } else { 0 }],
            )
        };
        let fleet = Fleet {
            dir: path,
            job: &cfg.job,
            members: &cfg.members,
            connect: &connect,
        };
        return if index == 0 {
            coordinate(&fleet, local)
        } else {
            serve(&fleet, index, local)
        };
    }
    let mut links = vec![];
    if cfg.members.len() > 1 {
        links.push(Pair::open(
            cfg.endpoint,
            (if cfg.members.len() == 2
                && (cfg.job.task == "engine01-2m"
                    || cfg.job.prompt.starts_with("perf-") && cfg.job.prompt.ends_with("-mac"))
            {
                index == 1
            } else {
                index != 1
            })
            .then_some(cfg.worker),
            cfg.rendezvous,
            certificate.to_vec(),
            required(d, "key.der")?,
            &cfg.pin,
        )?);
    }
    if let Some(address) = cfg.third {
        links.push(Pair::open(
            address,
            None,
            false,
            certificate.to_vec(),
            required(d, "key.der")?,
            &cfg.members[2],
        )?);
    }
    paired::cohort::run(path, &cfg.job, local, &cfg.members, index, links)
}

pub(crate) fn command(path: &Path, mode: &OsStr, args: Vec<OsString>) -> io::Result<()> {
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    if mode.to_str().is_some_and(|m| m.starts_with("--memory-")) {
        return memory::command(path, mode, &args);
    }
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    if mode.to_str().is_some_and(|m| m.starts_with("--fragment-")) {
        return fragment::command(path, mode, &args);
    }
    #[cfg(feature = "memory-transfer-lab")]
    if mode.to_str().is_some_and(|m| m.starts_with("--cache-")) {
        return cache::command(path, mode, &args);
    }
    let command = mode.to_str().ok_or_else(invalid)?;
    if ["--memory-", "--fragment-", "--cache-"]
        .iter()
        .any(|prefix| command.starts_with(prefix))
        || (command.starts_with("--engine-") && !cfg!(feature = "lab-engine"))
    {
        return Err(invalid());
    }
    if mode != "--engine-stop" {
        base_enabled(path)?;
    }
    if mode == "--lab-limits" {
        return crate::ownership::limits::configure(
            path,
            super::host::platform_default_policy(),
            &args,
        );
    }
    let d = Directory::open(path).map_err(io::Error::other)?;
    if let Some(raw) = d.read("engine02.json", 16384).map_err(io::Error::other)? {
        return engine02::command(path, &d, &raw, mode, &args);
    }
    let record = required(&d, "pair.json")?;
    let mut cfg: Enrollment = serde_json::from_slice(&record)?;
    cfg.job.validate()?;
    let cohort_mode = cfg.job.model() == "cohort";
    if cfg.apple_suffix
        && (cohort_mode
            || cfg.rendezvous
            || !matches!(
                cfg.job.task.as_str(),
                "diagnostic" | "generate" | "diagnostic-3b" | "sample-3b" | "isolate-3b"
            )
            || cfg.coordinator != cfg!(windows))
    {
        return Err(invalid());
    }
    if !cohort_mode
        && ((cfg!(not(windows)) && !cfg.apple_suffix)
            || !cfg.members.is_empty()
            || cfg.third.is_some())
    {
        return Err(invalid());
    }
    let certificate = required(&d, "leaf.der")?;
    let id = Sha256::digest(&certificate)
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect::<String>();
    if cohort_mode {
        member(&cfg, &id)?;
    }
    let experimental = cfg.job.engine01() || cfg.job.queue01();
    if !experimental
        && d.read("engine-consent-v2.json", 2048)
            .map_err(io::Error::other)?
            .is_some()
    {
        return Err(invalid());
    }
    if experimental {
        let config = lab::digest(&record);
        if mode == "--engine-consent" {
            return lab::enroll(path, &config, scope(&cfg), &args);
        }
        let session = lab::check(path, &config, scope(&cfg), mode == "--engine-stop")?;
        if mode == "--engine-status" && args.is_empty() {
            println!(
                "{}",
                json!({"generation":session.generation,"expires":session.expires})
            );
            return Ok(());
        }
    } else if mode.to_str().is_some_and(|s| s.starts_with("--engine-")) {
        return Err(invalid());
    }
    if mode == "--engine-boundary" {
        let [scope, producer, pin] = args.as_slice() else {
            return Err(invalid());
        };
        if !cfg.coordinator
            || !cfg.job.engine01()
            || cfg.job.prompt != "engine01-export"
            || cfg.holdout
        {
            return Err(invalid());
        }
        let scope = scope.to_str().ok_or_else(invalid)?;
        let producer = producer.to_str().ok_or_else(invalid)?;
        let lock = d.lock_file("pair.lock").map_err(io::Error::other)?;
        lock.try_lock().map_err(io::Error::other)?;
        let bytes = d
            .read("result.json", 1 << 20)
            .map_err(io::Error::other)?
            .ok_or_else(invalid)?;
        let checksum = |raw: &[u8]| {
            Sha256::digest(raw)
                .iter()
                .map(|x| format!("{x:02x}"))
                .collect::<String>()
        };
        if pin.to_str() != Some(checksum(&bytes).as_str()) {
            return Err(invalid());
        }
        let report: Value = serde_json::from_slice(&bytes)?;
        if report["job"] != json!(cfg.job) || required(&d, "pair.json")? != record {
            return Err(invalid());
        }
        let manifest = paired::engine01::tail::partition(&report, scope, producer)?;
        enabled(path)?;
        d.create(&format!("boundary-{scope}.json"), &manifest)
            .map_err(io::Error::other)?;
        println!("{}", checksum(&manifest));
        return Ok(());
    }
    if mode == "--engine-stop" {
        if !args.is_empty() || !(cfg.job.engine01() || cfg.job.queue01()) || cfg.holdout {
            return Err(invalid());
        }
        // No lock takeover. The monitor still owns teardown and accounting.
        if d.read("revoked", 64).map_err(io::Error::other)?.is_some() {
            return Ok(());
        }
        return d.create("revoked", b"requested").map_err(io::Error::other);
    }
    if mode == "--engine-plan"
        || (cfg.coordinator && cfg.job.prompt == "engine01-r3" && mode == "--pair-run")
    {
        if !cfg.coordinator
            || !(cfg.job.engine01() || cfg.job.queue01())
            || !args.is_empty()
            || cfg.holdout
        {
            return Err(invalid());
        }
        let forecast: paired::engine01::placement::Request =
            serde_json::from_slice(&required(&d, "calibration.json")?)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| invalid())?
            .as_millis();
        let choice = forecast.choose(now.try_into().map_err(|_| invalid())?, cfg.job.engine01())?;
        if choice.members.first() != Some(&id) {
            return Err(invalid());
        }
        if mode == "--engine-plan" {
            println!("{}", serde_json::to_string(&choice)?);
            return Ok(());
        }
        if choice.members != cfg.members {
            return Err(io::Error::other(
                "enroll the selected participants before dispatch",
            ));
        }
        enabled(path)?;
        d.replace("forecast.json", &serde_json::to_vec(&choice)?)
            .map_err(io::Error::other)?;
    }
    let evaluating = mode == "--cohort-eval";
    if cfg.holdout
        && (!cohort_mode || !cfg.coordinator || cfg.job.prompt == "ns-042" || mode == "--pair-run")
    {
        return Err(invalid());
    }
    if cfg.job.queue01() && (evaluating || cfg.holdout) {
        return Err(invalid());
    }
    if cfg.job.ticket_data() && evaluating && !cfg.holdout {
        return Err(invalid());
    }
    if mode == "--engine-worker" {
        if !cfg.job.queue01() || cfg.coordinator || !args.is_empty() {
            return Err(invalid());
        }
        // One scoped supervisor. Only the bounded recovery profile may ask
        // for a second process, after an observed clean exit with an outbox.
        let guard = d.lock_file("supervisor.lock").map_err(io::Error::other)?;
        guard.try_lock().map_err(io::Error::other)?;
        for attempt in 0..2 {
            enabled(path)?;
            if required(&d, "pair.json")? != record {
                return Err(invalid());
            }
            let mut process = Command::new(std::env::current_exe()?)
                .arg(path)
                .arg("--pair-run")
                .stdin(Stdio::null())
                .spawn()?;
            let process_id = process.id();
            if !process.wait()?.success() {
                return Err(io::Error::other("unreconciled worker exit"));
            }
            let result: Value = serde_json::from_slice(&required(&d, "result.json")?)?;
            if result["state"] == "completed" {
                return Ok(());
            }
            if result["state"] != "pending_reconciliation"
                || !matches!(cfg.job.prompt.as_str(), "queue01-t3f" | "queue01-recovery")
                || attempt != 0
                || !path.join("pending.json").is_file()
            {
                return Err(invalid());
            }
            d.create(
                "previous-worker.json",
                &serde_json::to_vec(&json!({"pid":process_id,"state":result}))?,
            )
            .map_err(io::Error::other)?;
            std::thread::sleep(Duration::from_millis(
                100 + getrandom::u64().map_err(|_| invalid())? % 150,
            ));
        }
        return Err(invalid());
    }
    if evaluating && !(cohort_mode && cfg.coordinator) {
        return Err(invalid());
    }
    if mode == "--pair-proof" || mode == "--pair-revoke" {
        if !args.is_empty() || cfg.job.task != "reason" {
            return Err(invalid());
        }
        if mode == "--pair-revoke" {
            d.replace("source-revoked", b"revoked")
                .map_err(io::Error::other)?;
        }
        let report = proof(path, &d, &cfg).unwrap_or_else(
            |_| json!({"status":"UNKNOWN","reason":"Source unavailable, changed or revoked"}),
        );
        println!("{report}");
        return Ok(());
    }
    if mode == "--pair-chat" {
        if cfg.job.task != "generate" || !cfg.coordinator {
            return Err(invalid());
        }
        let mut prompt = String::new();
        io::stdin().take(513).read_to_string(&mut prompt)?;
        cfg.job.prompt = prompt;
        cfg.job.validate()?;
    }
    if !kvalah_offload::preview_prompt_allowed(&cfg.job.prompt) {
        return Err(invalid());
    }
    if !evaluating && mode != "--pair-run" && mode != "--pair-chat" {
        let [role, cut] = args.as_slice() else {
            return Err(invalid());
        };
        let role = role.to_str().ok_or_else(invalid)?;
        let cut = cut
            .to_str()
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(invalid)?;
        let valid = match cfg.job.task.as_str() {
            _ if cfg.job.queue01() => cut == 24 && role == "evaluate",
            _ if cfg.job.ticket_data() => {
                cut == 24
                    && if cfg.holdout {
                        role == "evaluate" && cfg.coordinator
                    } else {
                        role == "train"
                    }
            }
            _ if cohort_mode && cfg.holdout => cut == 24 && role == "evaluate" && cfg.coordinator,
            _ if cohort_mode => {
                cut == 24 && (role == "train" || (role == "evaluate" && cfg.coordinator))
            }
            "bulk" => false,
            "reason" => role == "reference" && cut == 24,
            "generate" | "diagnostic" | "diagnostic-3b" | "sample-3b" | "isolate-3b" => {
                role == if cfg.coordinator { "prefix" } else { "suffix" }
                    && if cfg.job.model() == "ministral" {
                        (1..26).contains(&cut)
                    } else {
                        cut == 12
                    }
            }
            _ => role == "train" && cut == 24,
        };
        if !valid {
            return Err(invalid());
        }
        #[cfg(windows)]
        if mode == "--pair-guardian" {
            return windows::guardian(path, role, cut);
        }
        if mode != "--pair-compute" {
            return Err(invalid());
        }
        #[cfg(windows)]
        if !windows::attached()? {
            return Err(invalid());
        }
        enabled(path)?;
        return run_stage(
            path,
            &cfg.python,
            &cfg.model,
            role,
            &cfg.uuid,
            &[
                if cfg.job.queue01() {
                    "queue01"
                } else if cfg.job.ticket_data() {
                    if cfg.holdout {
                        "tickets-test"
                    } else if cfg.job.engine01() {
                        if paired::engine01::tail::fingerprint(&cfg.job.prompt).is_some()
                            && cfg.members.len() > 1
                            && !cfg!(target_os = "macos")
                        {
                            "engine01-r2"
                        } else {
                            cfg.job.prompt.as_str()
                        }
                    } else {
                        "tickets"
                    }
                } else if cohort_mode && role == "evaluate" && cfg.holdout {
                    "blind"
                } else if cfg.job.task == "cohort-1" && cfg.job.prompt == "perf-P-4" {
                    "profile"
                } else if cohort_mode && cfg.job.prompt == "ns-042" {
                    "ns"
                } else {
                    cfg.job.model()
                }
                .into(),
                cut.to_string(),
                cfg.job.seed.to_string(),
            ],
        );
    }
    if !args.is_empty() || !(1..=1_000_000).contains(&cfg.layer_us) {
        return Err(invalid());
    }
    let lock = d.lock_file("pair.lock").map_err(io::Error::other)?;
    lock.try_lock().map_err(io::Error::other)?;
    let mut local = Local {
        path,
        stage: None,
        enrollment: &record,
        engine: cfg.job.engine01() || cfg.job.queue01(),
        backend: None,
    };
    if evaluating {
        let prior = d
            .read("result.json", 1 << 20)
            .map_err(io::Error::other)?
            .ok_or_else(invalid)?;
        let report: Value = serde_json::from_slice(&prior)?;
        for name in ["evaluation.json", "progress.json", "admission.json"] {
            d.replace(name, b"null").map_err(io::Error::other)?;
        }
        let ready = await_admission(path, &d, &cfg, &record);
        d.replace("admission.json", b"null")
            .map_err(io::Error::other)?;
        ready?;
        let result = paired::cohort::evaluate(path, &cfg.job, &mut local, &report, cfg.holdout)?;
        return d
            .replace("evaluation.json", &serde_json::to_vec(&result)?)
            .map_err(io::Error::other);
    }
    // A failed connection, process exit or power loss must never expose a stale success.
    enabled(path)?;
    let attempt = getrandom::u64().map_err(|_| invalid())?.to_string();
    // Invalidate transient views under the single-session lock, before publishing
    // a new prompt. Durable rounds, ledger, receipts and artifacts are retained.
    let queued = Instant::now();
    for file in [
        "evaluation.json",
        "admission.json",
        "cohort.json",
        "progress.json",
        "stream.json",
        "placement.json",
        "prefix.json",
        "suffix.json",
        "train-local.json",
        "train-peer.json",
    ] {
        d.replace(file, b"null").map_err(io::Error::other)?;
    }
    d.replace(
        "result.json",
        &serde_json::to_vec(
            &json!({"attempt":attempt,"state":"interrupted","job":cfg.job,"kv":"unconfirmed"}),
        )?,
    )
    .map_err(io::Error::other)?;
    if cfg.job.task != "bulk" {
        let ready = await_admission(path, &d, &cfg, &record);
        if let Err(e) = ready {
            d.replace("admission.json", b"null")
                .map_err(io::Error::other)?;
            return Err(e);
        }
    }
    if required(&d, "leaf.der")? != certificate || required(&d, "pair.json")? != record {
        return Err(invalid());
    }
    let admission_us = queued.elapsed().as_micros();
    d.replace(
        "admitted.json",
        &serde_json::to_vec(&json!({"attempt":attempt,"admission_us":admission_us}))?,
    )
    .map_err(io::Error::other)?;
    let started = Instant::now();
    let result = if cohort_mode {
        cohort(path, &d, &cfg, &certificate, &id, &mut local)
    } else {
        #[cfg(not(any(windows, target_os = "macos")))]
        return Err(invalid());
        #[cfg(any(windows, target_os = "macos"))]
        {
            if id == cfg.pin {
                return Err(invalid());
            }
            let connection = if cfg.job.single() {
                None
            } else {
                Some((
                    Pair::open(
                        cfg.endpoint,
                        (cfg.coordinator != cfg.apple_suffix).then_some(cfg.worker),
                        cfg.rendezvous,
                        certificate,
                        required(&d, "key.der")?,
                        &cfg.pin,
                    )?,
                    cfg.coordinator,
                ))
            };
            #[cfg(target_os = "macos")]
            let cap = {
                let (total, available, limit, reserve) =
                    super::super::mlx_preflight::Memory::sample()
                        .and_then(|m| m.suffix_budget(&host::platform_default_policy(), 3u64 << 30))
                        .map_err(|_| io::Error::other("Apple admission"))?;
                json!({"identity":id,"expected":cfg.pin,"total":total,"free":available,"ram":available,
                    "layer_us":cfg.layer_us,"backend":"MLX fp16","mlx_limit":limit,"reserve":reserve,"pressure":"normal"})
            };
            #[cfg(windows)]
            let cap = {
                let sample = NvidiaGpu::open(&cfg.uuid)?.sample()?;
                let sensors = windows_preflight::host_sensors().map_err(|_| invalid())?;
                json!({"identity":id,"expected":cfg.pin,"total":sample.total_bytes,"free":sample.free_bytes,"ram":sensors.ram_available_bytes,
     "temperature":sample.temperature_c,"layer_us":cfg.layer_us,"backend":"CUDA fp16"})
            };

            // The synthetic stream has no subprocess. Hold the existing host transfer
            // lease until the synchronous receiver, open files and socket have dropped.
            #[cfg(windows)]
            let transfer = (cfg.job.task == "bulk")
                .then(|| crate::ownership::Lease::take(path, Workload::ModelTransfer))
                .transpose()?;
            let result = paired::run(path, &cfg.job, &mut local, cap, connection);
            #[cfg(windows)]
            if let Some(lease) = transfer {
                lease.quiesced()?;
            }
            result
        }
    };
    let summary = match &result {
        Ok(r) if cfg.job.queue01() && r.get("pending_reconciliation").is_some() => {
            json!({"attempt":attempt,"state":"pending_reconciliation","job":cfg.job,"result":r,"wall_ms":started.elapsed().as_millis()})
        }
        Ok(r) => {
            json!({"attempt":attempt,"state":"completed","job":cfg.job,"result":r,"wall_ms":started.elapsed().as_millis()})
        }
        Err(_) => {
            json!({"attempt":attempt,"state":"interrupted","job":cfg.job,"kv":"discarded","recovery":"reconnect and prefill or resume committed round"})
        }
    };
    d.replace("result.json", &serde_json::to_vec(&summary)?)
        .map_err(io::Error::other)?;
    result.map(drop)
}

fn proof(path: &Path, dir: &Directory, cfg: &Enrollment) -> io::Result<Value> {
    use kvalah_offload::{Control, Workspace};
    let current = || -> io::Result<String> {
        if path.join("source-revoked").try_exists()? {
            return Err(invalid());
        }
        let grant = required(dir, "records.sha256")?;
        let source = dir.child("sources", false).map_err(io::Error::other)?;
        let data = required(&source, "records.txt")?;
        let hash = Sha256::digest(&data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        if grant != hash.as_bytes() {
            return Err(invalid());
        }
        Ok(hash)
    };
    let hash = current()?;
    let r: Value = serde_json::from_slice(&required(dir, "result.json")?)?;
    if r["state"] != "completed"
        || r["job"] != serde_json::to_value(&cfg.job)?
        || r["result"]["question"] != cfg.job.prompt
    {
        return Err(invalid());
    }
    let hypothesis = r["result"]["hypothesis"].as_str().ok_or_else(invalid)?;
    let workspace = Workspace::open(&path.join("sources"), &[]).map_err(|_| invalid())?;
    let c = Control::new(Duration::from_secs(2));
    let mut report = match workspace.check_statement(&cfg.job.prompt, hypothesis, &c) {
        Ok(v) => v,
        Err(reason) => json!({"status":"UNKNOWN","reason":format!("{reason:?}")}),
    };
    if current()? != hash {
        return Err(invalid());
    }
    report["source_sha256"] = json!(hash);
    Ok(report)
}

#[cfg(all(test, windows))]
mod cohort_tests {
    use super::*;
    #[test]
    fn cohort_roster_rejects_duplicates_wrong_role_and_wrong_peer() {
        let me = "a".repeat(64);
        let peer = "b".repeat(64);
        let third = "c".repeat(64);
        let mut cfg:Enrollment=serde_json::from_value(json!({
 "job":{"task":"cohort-3","limit":3,"generation":1,"experiment":"enrol","seed":39017,"prompt":"bounded"},
 "coordinator":true,"python":"local","model":"local","uuid":"local",
 "worker":"127.0.0.1","endpoint":"127.0.0.1:15551","third":"127.0.0.1:15552","layer_us":1,"rendezvous":true,
 "members":[me,peer,third],"pin":peer})).unwrap();
        assert_eq!(member(&cfg, &me).unwrap(), 0);
        assert!(member(&cfg, &peer).is_err());
        cfg.members[2] = peer.clone();
        assert!(member(&cfg, &me).is_err());
        cfg.members[2] = third.clone();
        cfg.pin = third;
        assert!(member(&cfg, &me).is_err());
        cfg.pin = peer;
        cfg.third = None;
        assert!(member(&cfg, &me).is_err());
    }
}
