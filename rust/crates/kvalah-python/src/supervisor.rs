use crate::JsonlDecoder;
use kvalah_platform::{OwnedProcess, interpreter};
use kvalah_protocol::dto::Backend;
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Condvar, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
const MAX_LINE: usize = 256 * 1024;
const MAX_PENDING: usize = 32;
const HISTORY: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    code: String,
    cleanup: Option<CleanupDiagnostic>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct CleanupDiagnostic {
    origin: &'static str,
    trigger: String,
    stage: &'static str,
    os_errno: Option<i32>,
    os_kind: std::io::ErrorKind,
}
impl Error {
    pub fn new(code: &str) -> Self {
        Self {
            code: code.into(),
            cleanup: None,
        }
    }
    pub fn code(&self) -> &str {
        &self.code
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.code)?;
        if let Some(d) = &self.cleanup {
            write!(
                f,
                " origin={} trigger={} stage={} errno={:?} kind={:?}",
                d.origin, d.trigger, d.stage, d.os_errno, d.os_kind
            )?;
        }
        Ok(())
    }
}
impl std::error::Error for Error {}
type Reply = Result<Value, Error>;

#[derive(Clone, Debug)]
pub struct NativeEvaluation {
    pub backend: Backend,
    pub model: PathBuf,
    pub scratch: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub python: PathBuf,
    pub python_root: PathBuf,
    pub threads: usize,
    /// Explicitly enables the Sidecar's CPU test backend. Off by default.
    pub test_backend: bool,
    /// Trusted application-owned scratch directory containing synthetic tokenization fixtures.
    pub test_tokenizer_dir: Option<PathBuf>,
    /// Application-owned directory for verified CPU/mock Worker jobs.
    pub test_worker_dir: Option<PathBuf>,
    /// Locally configured CPU Fusion model. Requests cannot supply an alternate model path.
    pub fusion_model_dir: Option<PathBuf>,
    /// Trusted local paths. The evaluation contract cannot choose files or a backend.
    pub native_evaluation: Option<NativeEvaluation>,
    /// Separate, locally selected training capability. Never inferred from a request.
    pub native_training: Option<NativeEvaluation>,
    /// Trusted executable that hosts the application-owned Unix sidecar guard.
    pub test_unix_guard: Option<PathBuf>,
}
impl Config {
    pub fn new(python: PathBuf, python_root: PathBuf) -> Self {
        Self {
            python,
            python_root,
            threads: 1,
            test_backend: false,
            test_tokenizer_dir: None,
            test_worker_dir: None,
            fusion_model_dir: None,
            native_evaluation: None,
            native_training: None,
            test_unix_guard: None,
        }
    }
    fn command(&self) -> Result<Command, Error> {
        let python = interpreter(&self.python).map_err(|_| Error::new("SETUP_REQUIRED"))?;
        if !self.python_root.is_absolute()
            || !self.python_root.join("kvalah_compute/sidecar.py").is_file()
            || !(1..=256).contains(&self.threads)
        {
            return Err(Error::new("SETUP_REQUIRED"));
        }
        let mut cmd = if let Some(guard) = &self.test_unix_guard {
            if !cfg!(unix)
                || !(self.test_backend
                    || self.native_evaluation.is_some()
                    || self.native_training.is_some())
                || !guard.is_absolute()
                || !guard.is_file()
            {
                return Err(Error::new("SETUP_REQUIRED"));
            }
            let mut command = Command::new(guard);
            command
                .arg("guard-sidecar")
                .arg(python)
                .arg(std::process::id().to_string());
            command
        } else {
            let mut command = Command::new(python);
            command.args(["-u", "-m", "kvalah_compute.sidecar"]);
            command
        };
        cmd.current_dir(&self.python_root)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in [
            "PATH",
            "SYSTEMROOT",
            "WINDIR",
            "TEMP",
            "TMP",
            "TMPDIR",
            "HOME",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "CUDA_PATH",
            "CUDA_VISIBLE_DEVICES",
            "LANG",
            "LC_ALL",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        // libuv restores USERNAME when constructing a Windows environment. Without it
        // getpass.getuser() falls back to Unix pwd, breaking Torch Inductor/PEFT imports.
        #[cfg(windows)]
        if let Some(name) = std::env::var_os("USERNAME") {
            cmd.env("USERNAME", name);
        }
        cmd.env("PYTHONPATH", &self.python_root);
        for (key, v) in [
            ("PYTHONNOUSERSITE", "1"),
            ("PYTHONDONTWRITEBYTECODE", "1"),
            ("PYTHONUNBUFFERED", "1"),
            ("HF_HUB_OFFLINE", "1"),
            ("TRANSFORMERS_OFFLINE", "1"),
            ("HF_HUB_DISABLE_TELEMETRY", "1"),
            ("TOKENIZERS_PARALLELISM", "false"),
            ("PYTORCH_CUDA_ALLOC_CONF", "expandable_segments:True"),
            ("PYTHONUTF8", "1"),
            ("PYTHONIOENCODING", "utf-8"),
        ] {
            cmd.env(key, v);
        }
        for k in [
            "OMP_NUM_THREADS",
            "MKL_NUM_THREADS",
            "OPENBLAS_NUM_THREADS",
            "VECLIB_MAXIMUM_THREADS",
            "KVALAH_SIDECAR_THREADS",
        ] {
            cmd.env(k, self.threads.to_string());
        }
        if self.test_backend {
            cmd.env("KVALAH_COMPUTE_TEST", "1")
                .env("CUDA_VISIBLE_DEVICES", "");
        }
        Ok(cmd)
    }
}
fn bounded<T>(items: &mut VecDeque<T>, value: T) {
    if items.len() == HISTORY {
        items.pop_front();
    }
    items.push_back(value);
}

fn local_model_directory(directory: &Path) -> Result<PathBuf, Error> {
    if !directory.is_absolute()
        || !directory
            .symlink_metadata()
            .is_ok_and(|entry| entry.is_dir())
        || !directory
            .join("config.json")
            .symlink_metadata()
            .is_ok_and(|entry| entry.is_file())
    {
        return Err(Error::new("MODEL_REQUIRED"));
    }
    directory
        .canonicalize()
        .map_err(|_| Error::new("MODEL_REQUIRED"))
}

fn private_work(directory: &Path, member: &str) -> Result<PathBuf, Error> {
    if !directory.is_absolute()
        || !directory.symlink_metadata().is_ok_and(|m| m.is_dir())
        || !directory
            .join(member)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    {
        return Err(Error::new("FORBIDDEN"));
    }
    directory
        .canonicalize()
        .map_err(|_| Error::new("FORBIDDEN"))
}

fn evaluation_permits(rows: u64, passes: u64, warm: bool) -> VecDeque<u64> {
    let mut permits = VecDeque::from([0]);
    if !warm {
        permits.push_back(0);
    }
    for pass in 0..passes {
        let first = rows * pass + 1;
        permits.push_back(first);
        permits.extend(first..first + rows);
    }
    permits.push_back(rows * passes + 1);
    permits
}

#[test]
fn native_evaluation_permit_order_matches_paired_and_cold_warm_runs() {
    // Load plus warmup and the same three rows for each pass.
    assert_eq!(
        evaluation_permits(3, 2, true),
        [0, 1, 1, 2, 3, 4, 4, 5, 6, 7]
    );
    // Cold and warm residency each use the same two-row preflight.
    assert_eq!(evaluation_permits(2, 2, false), [0, 0, 1, 1, 2, 3, 3, 4, 5]);
}
struct Pending {
    tx: SyncSender<Reply>,
    permits: PermitMode,
}

enum PermitMode {
    None,
    Tokenize,
    Preflight {
        next: usize,
        waiting: bool,
    },
    Evaluation {
        next: u64,
        last: u64,
        waiting: bool,
    },
    Sequence {
        steps: VecDeque<u64>,
        waiting: bool,
    },
    Worker {
        max_step: u64,
        next_min: u64,
        waiting: Option<u64>,
    },
}
#[derive(Default)]
struct State {
    seq: u64,
    pending: HashMap<String, Pending>,
    terminal: Option<Error>,
    stopping: bool,
    cleanup_result: Option<Result<(), Error>>,
    events: VecDeque<Value>,
    logs: VecDeque<String>,
}
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    child: Mutex<OwnedProcess>,
    write: SyncSender<Vec<u8>>,
}
impl Shared {
    fn finish(&self, error: Error, origin: &'static str) {
        {
            let mut s = self.state.lock().unwrap();
            if s.terminal.is_some() {
                return;
            }
            s.terminal = Some(error.clone());
            for (_, pending) in s.pending.drain() {
                let _ = pending.tx.try_send(Err(error.clone()));
            }
        }
        let mut child = self.child.lock().unwrap();
        let result = child.terminate().map(|_| ()).map_err(|cause| Error {
            code: "SIDECAR_REAP_FAILED".into(),
            cleanup: Some(CleanupDiagnostic {
                origin,
                trigger: error.code,
                stage: child.termination_stage(),
                os_errno: cause.raw_os_error(),
                os_kind: cause.kind(),
            }),
        });
        let mut s = self.state.lock().unwrap();
        if let Err(failure) = &result {
            s.terminal = Some(failure.clone());
        }
        s.cleanup_result = Some(result);
        self.changed.notify_all();
    }
    fn send(&self, frame: Value) -> Result<(), Error> {
        let mut bytes = serde_json::to_vec(&frame).map_err(|_| Error::new("INVALID_SCHEMA"))?;
        if bytes.len() > MAX_LINE {
            return Err(Error::new("TOO_LARGE"));
        }
        bytes.push(b'\n');
        self.write.try_send(bytes).map_err(|e| match e {
            mpsc::TrySendError::Full(_) => Error::new("BACKPRESSURE"),
            mpsc::TrySendError::Disconnected(_) => Error::new("SIDECAR_EXIT"),
        })
    }
    fn message(&self, m: Value) -> Result<(), Error> {
        let mut state = self.state.lock().unwrap();
        if state.terminal.is_some() {
            return Ok(());
        }
        let id = m["id"].as_str().unwrap_or("");
        match m["type"].as_str() {
            Some("result" | "error") => {
                let Some(pending) = state.pending.remove(id) else {
                    bounded(&mut state.logs, "unmatched sidecar response".into());
                    return Ok(());
                };
                let reply = if m["type"] == "result" && m.get("data").is_some() {
                    Ok(m["data"].clone())
                } else {
                    let code = m["code"].as_str().filter(|s| {
                        s.len() <= 64
                            && s.bytes()
                                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                    });
                    Err(Error::new(code.unwrap_or("SIDECAR_ERROR")))
                };
                let _ = pending.tx.try_send(reply);
            }
            Some("permit_request") => {
                let step = m["step"].as_u64().ok_or(Error::new("INVALID_SCHEMA"))?;
                let pending = state.pending.get_mut(id).ok_or(Error::new("FORBIDDEN"))?;
                match &mut pending.permits {
                    PermitMode::Tokenize if step == 0 => {
                        self.send(json!({"cmd":"permit","id":id}))?
                    }
                    PermitMode::Preflight { next, waiting }
                        if [0, 0, 1].get(*next) == Some(&step) && !*waiting =>
                    {
                        *waiting = true;
                        bounded(&mut state.events, m);
                    }
                    PermitMode::Evaluation {
                        next,
                        last,
                        waiting,
                    } if step == next.saturating_sub(1) && step <= *last && !*waiting => {
                        *waiting = true;
                        bounded(&mut state.events, m);
                    }
                    PermitMode::Sequence { steps, waiting }
                        if steps.front() == Some(&step) && !*waiting =>
                    {
                        *waiting = true;
                        bounded(&mut state.events, m);
                    }
                    PermitMode::Worker {
                        max_step,
                        next_min,
                        waiting,
                    } if step <= *max_step && step >= *next_min && waiting.is_none() => {
                        *waiting = Some(step);
                        bounded(&mut state.events, m);
                    }
                    _ => return Err(Error::new("FORBIDDEN")),
                }
            }
            Some(kind) if !kind.is_empty() && kind.len() < 64 => {
                // Only deliver events associated with known requests. Diagnostic results never
                // control the governor or create a compute permit.
                if state.pending.contains_key(id) {
                    bounded(&mut state.events, m);
                }
            }
            _ => return Err(Error::new("INVALID_SCHEMA")),
        }
        Ok(())
    }
}
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)bearer\s+[^\s]+|\b(?:sk|hf|ghp|gho|xox[abp])[-_][a-z0-9_-]{8,}|[a-z]:\\users\\[^\\\s]+|/(?:users|home)/[^/\s]+|(?:token|secret|api[_-]?key|password)\s*[:=]\s*\S+").unwrap()
});
fn read_stderr(mut pipe: impl Read, mut log: impl FnMut(String)) -> Result<(), Error> {
    let mut buf = [0u8; 1024];
    let mut line = Vec::new();
    let mut truncated = false;
    loop {
        let n = pipe
            .read(&mut buf)
            .map_err(|_| Error::new("SIDECAR_STDERR"))?;
        // Flush a final unterminated diagnostic at EOF, including a crash message.
        for b in buf[..n].iter().copied().chain((n == 0).then_some(b'\n')) {
            if b == b'\n' {
                if !line.is_empty() {
                    // Discard oversized diagnostics entirely so an incomplete credential cannot leak.
                    let text = if truncated {
                        "[oversized diagnostic]".into()
                    } else {
                        SECRET
                            .replace_all(&String::from_utf8_lossy(&line), "[redacted]")
                            .chars()
                            .take(500)
                            .collect()
                    };
                    log(text);
                }
                truncated = false;
                line.clear();
            } else if line.len() < 2048 {
                line.push(b);
            } else {
                truncated = true;
            }
        }
        if n == 0 {
            return Ok(());
        }
    }
}
struct Owner {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}
impl Owner {
    fn join(&self) {
        for worker in self.threads.lock().unwrap().drain(..) {
            let _ = worker.join();
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.shared.finish(Error::new("SIDECAR_EXIT"), "owner_drop");
        self.join();
    }
}
#[derive(Clone)]
pub struct Supervisor {
    owner: Arc<Owner>,
    tokenizer: Option<PathBuf>,
    worker_tree: Option<PathBuf>,
    fusion_model: Option<PathBuf>,
    native_evaluation: Option<NativeEvaluation>,
    native_training: Option<NativeEvaluation>,
    test_backend: bool,
    pid: u32,
}
impl Supervisor {
    pub fn spawn(config: Config) -> Result<Self, Error> {
        let native_training = config
            .native_training
            .as_ref()
            .map(|setup| {
                if config.test_backend
                    || config.native_evaluation.is_some()
                    || config.test_worker_dir.is_some()
                    || config.fusion_model_dir.is_some()
                    || config.test_tokenizer_dir.is_some()
                    || !matches!(setup.backend, Backend::Cuda | Backend::Mlx)
                    || !setup.scratch.is_absolute()
                    || !setup.scratch.symlink_metadata().is_ok_and(|m| m.is_dir())
                {
                    return Err(Error::new("SETUP_REQUIRED"));
                }
                Ok(NativeEvaluation {
                    backend: setup.backend.clone(),
                    model: local_model_directory(&setup.model)?,
                    scratch: setup
                        .scratch
                        .canonicalize()
                        .map_err(|_| Error::new("SETUP_REQUIRED"))?,
                })
            })
            .transpose()?;
        let native_evaluation = config
            .native_evaluation
            .as_ref()
            .map(|setup| {
                if config.test_backend
                    || !matches!(setup.backend, Backend::Cuda | Backend::Mlx)
                    || !setup.scratch.is_absolute()
                    || !setup.scratch.symlink_metadata().is_ok_and(|m| m.is_dir())
                {
                    return Err(Error::new("SETUP_REQUIRED"));
                }
                Ok(NativeEvaluation {
                    backend: setup.backend.clone(),
                    model: local_model_directory(&setup.model)?,
                    scratch: setup
                        .scratch
                        .canonicalize()
                        .map_err(|_| Error::new("SETUP_REQUIRED"))?,
                })
            })
            .transpose()?;
        let tokenizer = match &config.test_tokenizer_dir {
            Some(p) if p.is_absolute() && p.is_dir() => {
                Some(p.canonicalize().map_err(|_| Error::new("SETUP_REQUIRED"))?)
            }
            Some(_) => return Err(Error::new("SETUP_REQUIRED")),
            None => None,
        };
        let worker_tree = match &config.test_worker_dir {
            Some(p) if config.test_backend && p.is_absolute() && p.is_dir() => {
                Some(p.canonicalize().map_err(|_| Error::new("SETUP_REQUIRED"))?)
            }
            Some(_) => return Err(Error::new("SETUP_REQUIRED")),
            None => None,
        };
        let fusion_model = match &config.fusion_model_dir {
            Some(p)
                if worker_tree.is_some()
                    && config.test_backend
                    && p.is_absolute()
                    && p.is_dir() =>
            {
                Some(p.canonicalize().map_err(|_| Error::new("SETUP_REQUIRED"))?)
            }
            Some(_) => return Err(Error::new("SETUP_REQUIRED")),
            None => None,
        };
        let mut child =
            OwnedProcess::spawn(config.command()?).map_err(|_| Error::new("SETUP_REQUIRED"))?;
        let pid = child.id().ok_or(Error::new("SIDECAR_EXIT"))?;
        let (mut stdin, mut stdout, stderr) =
            child.take_pipes().map_err(|_| Error::new("SIDECAR_EXIT"))?;
        let (write, rx) = mpsc::sync_channel::<Vec<u8>>(MAX_PENDING + 2);
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            child: Mutex::new(child),
            write,
        });
        let reader = Arc::clone(&shared);
        let output = thread::spawn(move || {
            let mut parser = JsonlDecoder::new(MAX_LINE);
            let mut buf = [0; 8192];
            let (reason, origin) = loop {
                match stdout.read(&mut buf) {
                    Ok(0) => {
                        break (
                            parser.finish().err().unwrap_or(Error::new("SIDECAR_EXIT")),
                            "stdout_eof",
                        );
                    }
                    Ok(n) => {
                        if let Err(error) = parser.push(&buf[..n], |value| reader.message(value)) {
                            break (error, "stdout_frame");
                        }
                    }
                    Err(_) => break (Error::new("SIDECAR_EXIT"), "stdout_read"),
                }
            };
            reader.finish(reason, origin);
        });
        let writer = Arc::clone(&shared);
        let input = thread::spawn(move || {
            loop {
                if writer.state.lock().unwrap().terminal.is_some() {
                    break;
                }
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(bytes) => {
                        if stdin.write_all(&bytes).is_err() {
                            writer.finish(Error::new("SIDECAR_EXIT"), "stdin_write");
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        });
        let logger = Arc::clone(&shared);
        let logs = thread::spawn(move || {
            if let Err(e) = read_stderr(stderr, |line| {
                bounded(&mut logger.state.lock().unwrap().logs, line)
            }) {
                logger.finish(e, "stderr_read");
            }
        });
        let owner = Arc::new(Owner {
            shared,
            threads: Mutex::new(vec![output, input, logs]),
        });
        Ok(Self {
            owner,
            tokenizer,
            worker_tree,
            fusion_model,
            native_evaluation,
            native_training,
            pid,
            test_backend: config.test_backend,
        })
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn take_events(&self) -> Vec<Value> {
        self.owner
            .shared
            .state
            .lock()
            .unwrap()
            .events
            .drain(..)
            .collect()
    }
    pub fn take_logs(&self) -> Vec<String> {
        self.owner
            .shared
            .state
            .lock()
            .unwrap()
            .logs
            .drain(..)
            .collect()
    }
    fn validate(&self, cmd: &str, args: &Value) -> Result<(), Error> {
        let fields = args.as_object().ok_or(Error::new("INVALID_SCHEMA"))?;
        match cmd {
            "probe" if fields.keys().all(|k| k == "backend") => {
                match args.get("backend").map(Value::as_str) {
                    None | Some(Some("cuda" | "mlx")) => Ok(()),
                    Some(Some("mock" | "torch-cpu-test")) if self.test_backend => Ok(()),
                    _ => Err(Error::new("UNSUPPORTED_BACKEND")),
                }
            }
            "release_model" if fields.is_empty() => Ok(()),
            "tokenize" => {
                let root = self.tokenizer.as_ref().ok_or(Error::new("FORBIDDEN"))?;
                if !fields.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "rows_path" | "model_dir" | "out_path" | "max_length"
                    )
                }) || !args["max_length"]
                    .as_u64()
                    .is_some_and(|n| (2..=256).contains(&n))
                {
                    return Err(Error::new("INVALID_SCHEMA"));
                }
                for key in ["rows_path", "model_dir"] {
                    let path = Path::new(args[key].as_str().ok_or(Error::new("INVALID_SCHEMA"))?);
                    if !path.is_absolute()
                        || !path.canonicalize().is_ok_and(|p| p.starts_with(root))
                    {
                        return Err(Error::new("FORBIDDEN"));
                    }
                }
                let out = Path::new(
                    args["out_path"]
                        .as_str()
                        .ok_or(Error::new("INVALID_SCHEMA"))?,
                );
                // A scratch-only, previously absent basename with a previously absent .tmp.
                if !out.is_absolute()
                    || out.file_name().is_none()
                    || out
                        .parent()
                        .and_then(|p| p.canonicalize().ok())
                        .is_none_or(|p| p != *root)
                    || std::fs::symlink_metadata(out).is_ok()
                    || std::fs::symlink_metadata(
                        out.as_os_str()
                            .to_owned()
                            .into_string()
                            .map_err(|_| Error::new("INVALID_SCHEMA"))?
                            + ".tmp",
                    )
                    .is_ok()
                {
                    return Err(Error::new("FORBIDDEN"));
                }
                Ok(())
            }
            _ => Err(Error::new("FORBIDDEN")),
        }
    }
    pub fn begin(&self, cmd: &str, args: Value) -> Result<Request, Error> {
        self.validate(cmd, &args)?;
        self.begin_frame(
            cmd,
            args,
            if cmd == "tokenize" {
                PermitMode::Tokenize
            } else {
                PermitMode::None
            },
        )
    }

    pub fn verify_fusion_model(&self) -> Reply {
        self.begin_verify_fusion_model()?
            .wait(Duration::from_secs(45))
    }

    pub fn begin_verify_fusion_model(&self) -> Result<Request, Error> {
        let model = self
            .fusion_model
            .as_ref()
            .or_else(|| self.native_evaluation.as_ref().map(|plan| &plan.model))
            .or_else(|| self.native_training.as_ref().map(|plan| &plan.model))
            .ok_or(Error::new("FORBIDDEN"))?;
        self.begin_frame("verify_model", json!({"model_dir":model}), PermitMode::None)
    }

    /// Execute only the signed holdout or the evaluation memory probe. Files
    /// must already be published in the application's private staging directory.
    pub fn begin_native_evaluation(
        &self,
        directory: &Path,
        plan: &Value,
    ) -> Result<Request, Error> {
        let setup = self
            .native_evaluation
            .as_ref()
            .ok_or(Error::new("FORBIDDEN"))?;
        let invalid = || Error::new("INVALID_SCHEMA");
        let operation = plan["operation"].as_str().ok_or_else(invalid)?;
        let mode = plan["evaluation_mode"].as_str().ok_or_else(invalid)?;
        let split = plan["split"].as_str().ok_or_else(invalid)?;
        let preflight = operation == "preflight";
        if !matches!(operation, "preflight" | "evaluate")
            || !matches!(mode, "bare" | "candidate" | "paired")
            || !matches!(split, "validation" | "test")
            || plan["backend"] != json!(setup.backend)
            || (mode == "bare") != plan["adapter_schema"].is_null()
            || !directory.symlink_metadata().is_ok_and(|m| m.is_dir())
        {
            return Err(invalid());
        }
        let directory = directory
            .canonicalize()
            .map_err(|_| Error::new("FORBIDDEN"))?;
        if directory.parent() != Some(&setup.scratch) {
            return Err(Error::new("FORBIDDEN"));
        }
        let context = plan["context"]
            .as_u64()
            .filter(|n| (2..=8192).contains(n))
            .ok_or_else(invalid)?;
        let rows = plan["expected_rows"]
            .as_u64()
            .filter(|n| (1..=4096).contains(n))
            .ok_or_else(invalid)?;
        let tokens = plan["expected_supervised_tokens"]
            .as_u64()
            .filter(|n| *n > 0 && *n <= rows * (context - 1))
            .ok_or_else(invalid)?;
        let mut paths = json!({"model_dir":setup.model});
        if preflight {
            if directory
                .join("probe.safetensors")
                .symlink_metadata()
                .is_ok()
            {
                return Err(Error::new("FORBIDDEN"));
            }
            paths["probe_dir"] = json!(directory);
        } else {
            for (key, name) in [("rows", "rows.json"), ("manifest", "manifest.json")] {
                private_work(&directory, name)?;
                paths[key] = json!(directory.join(name));
            }
            if mode != "bare" {
                private_work(&directory, "base.safetensors")?;
                paths["checkpoint"] = json!(directory.join("base.safetensors"));
            }
        }
        let passes = if mode == "paired" { 2 } else { 1 };
        let mut permits = evaluation_permits(if preflight { 1 } else { rows }, passes, false);
        if preflight {
            permits.extend(evaluation_permits(1, passes, true));
        }
        self.begin_frame(
            "fusion_evaluate",
            json!({"backend":setup.backend,"operation":operation,"evaluation_mode":mode,
                "model_files_digest":plan["model_sha256"],"adapter_schema":plan["adapter_schema"],
                "checkpoint_sha256":plan["checkpoint_sha256"],"dataset_manifest_sha256":plan["dataset_manifest_sha256"],
                "rows_sha256":plan["rows_sha256"],"expected_rows":rows,"expected_supervised_tokens":tokens,
                "max_length":context,"split":split,"retain_model":false,"evaluation_phase_telemetry":1,"paths":paths}),
            PermitMode::Sequence { steps: permits, waiting: false },
        )
    }

    /// The local controller, not a remote assignment, selects this directory.
    pub fn begin_model_verification(&self, directory: &Path) -> Result<Request, Error> {
        let directory = local_model_directory(directory)?;
        self.begin_frame(
            "verify_model",
            json!({"model_dir":directory}),
            PermitMode::None,
        )
    }

    /// Local disposable training measurement. Paths and permits are bound by Desktop.
    pub fn begin_memory_preflight(
        &self,
        directory: &Path,
        files: kvalah_core::Sha256Digest,
        backend: &str,
        mut args: Value,
    ) -> Result<Request, Error> {
        use std::collections::VecDeque;
        let supported = match backend {
            "mlx" => cfg!(all(target_os = "macos", target_arch = "aarch64")),
            "cuda" => cfg!(windows) && args["cuda_device_uuid"].is_string(),
            _ => false,
        };
        if !supported || self.test_backend {
            return Err(Error::new("FORBIDDEN"));
        }
        let directory = local_model_directory(directory)?;
        let steps = args["training"]["local_steps"]
            .as_u64()
            .filter(|n| (1..=8).contains(n))
            .ok_or(Error::new("INVALID_SCHEMA"))?;
        if !matches!(
            args["max_length"].as_u64(),
            Some(64 | 128 | 256 | 512 | 1024)
        ) || args["memory_limit_bytes"]
            .as_u64()
            .is_none_or(|n| n < 768 << 20)
        {
            return Err(Error::new("INVALID_SCHEMA"));
        }
        args["backend"] = json!(backend);
        args["model_files_digest"] = json!(files);
        args["paths"] = json!({"model_dir":directory});
        let mut permits = VecDeque::new();
        for phase in 0..2 {
            let first = 1 + phase * (steps + 1);
            permits.push_back(0);
            permits.extend(first..=first + steps);
            permits.push_back(first + steps + 2);
        }
        self.begin_frame(
            "fusion_memory_preflight",
            args,
            PermitMode::Sequence {
                steps: permits,
                waiting: false,
            },
        )
    }

    pub fn begin_preflight(
        &self,
        directory: &Path,
        backend: &str,
        files: kvalah_core::Sha256Digest,
        vocab: Option<u64>,
        task: Value,
    ) -> Result<Request, Error> {
        self.validate("probe", &json!({"backend":backend}))?;
        if !matches!(task["max_length"].as_u64(), Some(256 | 512)) {
            return Err(Error::new("INVALID_SCHEMA"));
        }
        let directory = local_model_directory(directory)?;
        self.begin_frame(
            "preflight",
            json!({"model_dir":directory,"backend":backend,
            "model_files_digest":files,"vocab_hint":vocab,"task":task}),
            PermitMode::Preflight {
                next: 0,
                waiting: false,
            },
        )
    }

    /// Desktop owns the scratch directory and copies the input into it before invoking Python.
    pub fn begin_local_tokenize(
        &self,
        scratch: &Path,
        model: &Path,
        context: u64,
    ) -> Result<Request, Error> {
        if !matches!(context, 256 | 512) {
            return Err(Error::new("INVALID_SCHEMA"));
        }
        let root = private_work(scratch, "rows.json")?;
        let model = local_model_directory(model)?;
        let output = root.join("tokenized.json");
        if output.symlink_metadata().is_ok()
            || root.join("tokenized.json.tmp").symlink_metadata().is_ok()
        {
            return Err(Error::new("FORBIDDEN"));
        }
        self.begin_frame("tokenize",json!({"rows_path":root.join("rows.json"),"model_dir":model,"out_path":output,"max_length":context}),
            PermitMode::Worker{max_step:0,next_min:0,waiting:None})
    }

    pub fn begin_local_evaluate(
        &self,
        scratch: &Path,
        model: &Path,
        backend: &str,
        digest: Option<kvalah_core::Sha256Digest>,
        task: Value,
        count: u64,
    ) -> Result<Request, Error> {
        self.validate("probe", &json!({"backend":backend}))?;
        if !matches!(backend, "mock" | "torch-cpu-test") || !(1..=4096).contains(&count) {
            return Err(Error::new("FORBIDDEN"));
        }
        let root = private_work(scratch, "rows.json")?;
        private_work(&root, "adapter.safetensors")?;
        let model = local_model_directory(model)?;
        self.begin_frame(
            "evaluate",
            json!({"model_dir":model,"model_files_digest":digest,"backend":backend,"task":task,
            "rows_path":root.join("rows.json"),"adapter_path":root.join("adapter.safetensors")} ),
            PermitMode::Evaluation {
                next: 0,
                last: count,
                waiting: false,
            },
        )
    }

    pub fn begin_local_peft_export(
        &self,
        scratch: &Path,
        profile: Value,
        meta: Value,
    ) -> Result<Request, Error> {
        let root = private_work(scratch, "adapter.safetensors")?;
        let output = root.join("export");
        if output.symlink_metadata().is_ok() {
            return Err(Error::new("FORBIDDEN"));
        }
        self.begin_frame(
            "export_peft",
            json!({"adapter_path":root.join("adapter.safetensors"),"out_dir":output,
            "profile":profile,"meta":meta}),
            PermitMode::None,
        )
    }

    /// Synthetic CPU generation. All model and weight paths belong to the
    /// provisioned supervisor. The caller must grant each work permit.
    pub fn begin_fusion_generation(
        &self,
        directory: &Path,
        request: &crate::FusionGeneration,
    ) -> Result<Request, Error> {
        let model = self.fusion_model.as_ref().ok_or(Error::new("FORBIDDEN"))?;
        let root = self.worker_tree.as_ref().ok_or(Error::new("FORBIDDEN"))?;
        let directory = directory
            .canonicalize()
            .map_err(|_| Error::new("FORBIDDEN"))?;
        if !self.test_backend || directory.parent() != Some(root) {
            return Err(Error::new("FORBIDDEN"));
        }
        let (frame, max_step) = request.frame(model, &directory)?;
        self.begin_frame(
            "fusion_generate",
            frame,
            PermitMode::Worker {
                max_step,
                next_min: 0,
                waiting: None,
            },
        )
    }

    /// CPU composition jobs may use only verified sources staged by the caller.
    pub fn begin_fusion_composition(
        &self,
        directory: &Path,
        mut args: Value,
        validation_rows: &[usize],
    ) -> Result<(Request, usize), Error> {
        let model = self.fusion_model.as_ref().ok_or(Error::new("FORBIDDEN"))?;
        let root = self.worker_tree.as_ref().ok_or(Error::new("FORBIDDEN"))?;
        let scope = || Error::new("FORBIDDEN");
        let invalid = || Error::new("INVALID_SCHEMA");
        let path = directory.canonicalize().map_err(|_| scope())?;
        if path.parent() != Some(root) || !directory.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(scope());
        }
        let stage = args["stage"].as_str().map(str::to_owned);
        let fit = matches!(stage.as_deref(), Some("router" | "loop"));
        if stage.is_some() && !fit {
            return Err(invalid());
        }
        let context = args["max_length"]
            .as_u64()
            .filter(|n| (2..=512).contains(n))
            .ok_or_else(invalid)?;
        let mut stream_digests = std::collections::BTreeSet::new();
        let sources = args["experts"]
            .as_array_mut()
            .filter(|v| (1..=16).contains(&v.len()))
            .ok_or_else(invalid)?;
        let count = sources.len() as u64;
        if !fit
            && (validation_rows.len() != count as usize
                || validation_rows.iter().any(|n| !(1..=32).contains(n)))
        {
            return Err(invalid());
        }
        for (i, source) in sources.iter_mut().enumerate() {
            if !source["spec"].is_object() || !source["sha256"].is_string() {
                return Err(invalid());
            }
            let name = format!("expert-{i}.safetensors");
            private_work(&path, &name)?;
            source["checkpoint"] = json!(path.join(name));
            let lane = if fit { "train" } else { "validation" };
            let field = format!("{lane}_sha256");
            let digest = source[&field]
                .as_str()
                .ok_or_else(invalid)?
                .parse::<kvalah_core::Sha256Digest>()
                .map_err(|_| invalid())?;
            stream_digests.insert(*digest.as_bytes());
            let file = format!("{lane}-{i}.json");
            private_work(&path, &file)?;
            source[lane] = json!(path.join(file));
        }
        for (scope_name, key) in [("router", "router_weights"), ("loop", "loop_weights")] {
            let digest = args[scope_name]["sha256"].clone();
            if digest.is_null() {
                args[key] = Value::Null;
            } else {
                let file = format!("{scope_name}.safetensors");
                private_work(&path, &file)?;
                args[key] = json!({"file":path.join(file),"sha256":digest});
            }
        }
        let mut permits = (0..=count).collect::<VecDeque<_>>();
        if fit {
            let steps = args["steps"]
                .as_u64()
                .filter(|n| (2..=128).contains(n))
                .ok_or_else(invalid)?;
            let streams = stream_digests.len() as u64;
            permits.extend((1..=steps).map(|step| streams + step));
            let file = path.join("fitted.safetensors");
            if file.symlink_metadata().is_ok()
                || file.with_extension("partial").symlink_metadata().is_ok()
            {
                return Err(scope());
            }
            args["output"] = json!(file);
        } else {
            for (i, &rows) in validation_rows.iter().enumerate() {
                permits.extend((0..rows as u64).map(|step| count + i as u64 + 1 + step));
            }
        }
        args["backend"] = json!("torch-cpu-test");
        args["paths"] = json!({"model_dir":model});
        args["max_length"] = json!(context);
        let total = permits.len();
        let command = if fit { "fusion_fit" } else { "fusion_compare" };
        let request = self.begin_frame(
            command,
            args,
            PermitMode::Sequence {
                steps: permits,
                waiting: false,
            },
        )?;
        Ok((request, total))
    }

    /// Paired Validation of the local tiny fixture. Paths are supplied by the supervisor.
    pub fn begin_fusion_validation(
        &self,
        directory: &Path,
        args: Value,
        rows: u64,
    ) -> Result<Request, Error> {
        self.begin_fusion_holdout(directory, args, rows, "validation")
    }

    pub fn begin_fusion_holdout(
        &self,
        directory: &Path,
        mut args: Value,
        rows: u64,
        split: &str,
    ) -> Result<Request, Error> {
        let model = self.fusion_model.as_ref().ok_or(Error::new("FORBIDDEN"))?;
        let root = self.worker_tree.as_ref().ok_or(Error::new("FORBIDDEN"))?;
        let dir = directory
            .canonicalize()
            .map_err(|_| Error::new("FORBIDDEN"))?;
        let object = args.as_object_mut().ok_or(Error::new("INVALID_SCHEMA"))?;
        if !matches!(split, "validation" | "test")
            || !(1..=4096).contains(&rows)
            || dir.parent() != Some(root)
            || !object.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "expert"
                        | "model_files_digest"
                        | "checkpoint_sha256"
                        | "rows_sha256"
                        | "max_length"
                )
            })
            || !["rows.json", "base.safetensors"].iter().all(|n| {
                dir.join(n)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && !m.is_symlink())
            })
        {
            return Err(Error::new("FORBIDDEN"));
        }
        object.insert("backend".into(), json!("torch-cpu-test"));
        object.insert("split".into(), json!(split));
        object.insert("retain_model".into(), json!(false));
        object.insert("paths".into(),json!({"model_dir":model,"checkpoint":dir.join("base.safetensors"),"rows":dir.join("rows.json")}));
        self.begin_frame(
            "fusion_evaluate",
            args,
            PermitMode::Worker {
                max_step: 2 * rows,
                next_min: 0,
                waiting: None,
            },
        )
    }

    /// Only the application-owned job and model directories can reach the Sidecar.
    pub fn begin_fusion_train(&self, directory: &Path, mut args: Value) -> Result<Request, Error> {
        let (model, root, backend) = match &self.native_training {
            Some(lane) => (&lane.model, &lane.scratch, json!(lane.backend)),
            None => (
                self.fusion_model.as_ref().ok_or(Error::new("FORBIDDEN"))?,
                self.worker_tree.as_ref().ok_or(Error::new("FORBIDDEN"))?,
                json!("torch-cpu-test"),
            ),
        };
        if !directory.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(Error::new("FORBIDDEN"));
        }
        let dir = directory
            .canonicalize()
            .map_err(|_| Error::new("FORBIDDEN"))?;
        let obj = args.as_object_mut().ok_or(Error::new("INVALID_SCHEMA"))?;
        let max_step = obj
            .get("training")
            .and_then(|t| t["local_steps"].as_u64())
            .filter(|n| (1..=200).contains(n))
            .ok_or(Error::new("INVALID_SCHEMA"))?;
        if dir.parent() != Some(root.as_path())
            || !obj.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "expert"
                        | "model_files_digest"
                        | "checkpoint_sha256"
                        | "rows_sha256"
                        | "max_length"
                        | "training"
                        | "expected_supervised_tokens"
                        | "parameter_mask"
                )
            })
            || !["rows.json", "base.safetensors"].iter().all(|name| {
                dir.join(name)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && !m.is_symlink())
            })
            || ["update.safetensors", "update.partial"]
                .iter()
                .any(|name| dir.join(name).symlink_metadata().is_ok())
        {
            return Err(Error::new("FORBIDDEN"));
        }
        obj.insert("backend".into(), backend);
        obj.insert("retain_model".into(), json!(false));
        obj.insert(
            "paths".into(),
            json!({"model_dir":model,"checkpoint":dir.join("base.safetensors"),
            "rows":dir.join("rows.json"),"result":dir.join("update.safetensors")}),
        );
        // The existing Fusion Sidecar requests one final permit before exporting the update.
        self.begin_frame(
            "fusion_train",
            args,
            PermitMode::Worker {
                max_step: max_step + 1,
                next_min: 0,
                waiting: None,
            },
        )
    }

    /// The caller has verified the signed task and artifacts. This entry
    /// point can run only the laboratory profile and never accepts model paths.
    pub fn begin_worker_train(
        &self,
        task: Value,
        directory: &Path,
        backend: &str,
    ) -> Result<Request, Error> {
        let root = self.worker_tree.as_ref().ok_or(Error::new("FORBIDDEN"))?;
        let dir = directory
            .canonicalize()
            .map_err(|_| Error::new("FORBIDDEN"))?;
        let max_step = task["local_steps"]
            .as_u64()
            .filter(|step| (1..=200).contains(step))
            .ok_or(Error::new("INVALID_SCHEMA"))?;
        if dir.parent() != Some(root.as_path())
            || !matches!(backend, "mock" | "torch-cpu-test")
            || task["profile"] != "tiny-test-ffa-r4"
            || !task["model_files_digest"].is_null()
            || !dir
                .join("base.safetensors")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && !m.is_symlink())
            || !dir
                .join("rows.json")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && !m.is_symlink())
        {
            return Err(Error::new("FORBIDDEN"));
        }
        let directory = dir.to_str().ok_or(Error::new("INVALID_SCHEMA"))?;
        self.begin_frame(
            "train",
            json!({
                "task":task,"paths":{"task_dir":directory,"model_dir":""},
                "backend":backend,"retain_model":false
            }),
            PermitMode::Worker {
                max_step,
                next_min: 0,
                waiting: None,
            },
        )
    }

    fn begin_frame(&self, cmd: &str, args: Value, permits: PermitMode) -> Result<Request, Error> {
        let shared = &self.owner.shared;
        let mut s = shared.state.lock().unwrap();
        if let Some(e) = &s.terminal {
            return Err(e.clone());
        }
        if s.stopping {
            return Err(Error::new("CANCELLED"));
        }
        if s.pending.len() >= MAX_PENDING {
            return Err(Error::new("BACKPRESSURE"));
        }
        s.seq = s.seq.checked_add(1).ok_or(Error::new("TOO_LARGE"))?;
        let id = format!("c{}", s.seq);
        let (tx, rx) = mpsc::sync_channel(1);
        let mut frame = args;
        frame["cmd"] = json!(cmd);
        frame["id"] = json!(id);
        shared.send(frame)?;
        s.pending.insert(id.clone(), Pending { tx, permits });
        Ok(Request {
            id,
            rx,
            owner: Arc::clone(&self.owner),
            done: false,
        })
    }
    pub fn call(&self, cmd: &str, args: Value, timeout: Duration) -> Reply {
        self.begin(cmd, args)?.wait(timeout)
    }
    pub fn shutdown(&self, grace: Duration) -> Result<(), Error> {
        let sh = &self.owner.shared;
        let mut s = sh.state.lock().unwrap();
        if !s.stopping && s.terminal.is_none() {
            s.stopping = true;
            let _ = sh.send(json!({"cmd":"shutdown"}));
        }
        let (state, _) = sh
            .changed
            .wait_timeout_while(s, grace, |s| s.terminal.is_none())
            .unwrap();
        drop(state);
        sh.finish(Error::new("SIDECAR_EXIT"), "shutdown");
        self.owner.join();
        // A concurrent external Request::cancel can own the OS cleanup. Joining
        // the stdio threads alone does not synchronize with that caller.
        let state = sh
            .changed
            .wait_while(sh.state.lock().unwrap(), |s| s.cleanup_result.is_none())
            .unwrap();
        state.cleanup_result.clone().expect("cleanup completed")
    }
}
pub struct Request {
    pub id: String,
    rx: Receiver<Reply>,
    owner: Arc<Owner>,
    done: bool,
}
impl Request {
    pub fn try_reply(&mut self) -> Option<Result<Value, Error>> {
        let reply = match self.rx.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err(Error::new("SIDECAR_EXIT")),
        };
        self.done = true;
        Some(reply)
    }

    pub fn permit_step(&self, step: u64) -> Result<(), Error> {
        let shared = &self.owner.shared;
        let mut state = shared.state.lock().unwrap();
        let pending = state
            .pending
            .get_mut(&self.id)
            .ok_or(Error::new("FORBIDDEN"))?;
        match &mut pending.permits {
            PermitMode::Worker {
                waiting, next_min, ..
            } if *waiting == Some(step) => {
                shared.send(json!({"cmd":"permit","id":self.id}))?;
                *next_min = step + 1;
                *waiting = None;
            }
            PermitMode::Preflight { next, waiting }
                if *waiting && [0, 0, 1].get(*next) == Some(&step) =>
            {
                shared.send(json!({"cmd":"permit","id":self.id}))?;
                *next += 1;
                *waiting = false;
            }
            PermitMode::Sequence { steps, waiting } if *waiting && steps.front() == Some(&step) => {
                shared.send(json!({"cmd":"permit","id":self.id}))?;
                steps.pop_front();
                *waiting = false;
            }
            PermitMode::Evaluation {
                next,
                last,
                waiting,
            } if *waiting && step == next.saturating_sub(1) && step <= *last => {
                shared.send(json!({"cmd":"permit","id":self.id}))?;
                *next += 1;
                *waiting = false;
            }
            _ => return Err(Error::new("FORBIDDEN")),
        }
        Ok(())
    }

    pub fn wait(self, timeout: Duration) -> Reply {
        self.wait_cancel(timeout, &AtomicBool::new(false))
    }
    pub fn wait_cancel(mut self, timeout: Duration, cancel: &AtomicBool) -> Reply {
        let start = Instant::now();
        loop {
            if cancel.load(Ordering::Acquire) {
                self.abort("CANCELLED");
                return Err(Error::new("CANCELLED"));
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            match self
                .rx
                .recv_timeout(remaining.min(Duration::from_millis(20)))
            {
                Ok(reply) => {
                    self.done = true;
                    return reply;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(Error::new("SIDECAR_EXIT"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) if start.elapsed() >= timeout => {
                    self.abort("SIDECAR_TIMEOUT");
                    return Err(Error::new("SIDECAR_TIMEOUT"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
    fn abort(&mut self, code: &str) {
        if self.done {
            return;
        }
        self.done = true;
        if self
            .owner
            .shared
            .state
            .lock()
            .unwrap()
            .pending
            .remove(&self.id)
            .is_some()
        {
            // Sidecar 0.4.0 cannot interrupt synchronous probe/import. Terminate only the
            // owned tree; waiters on this same child observe explicit cancellation.
            self.owner.shared.finish(Error::new(code), "request_abort");
        }
    }
    pub fn cancel(mut self) {
        self.abort("CANCELLED");
    }
}
impl Drop for Request {
    fn drop(&mut self) {
        self.abort("CANCELLED");
    }
}

#[cfg(test)]
mod stderr_tests {
    use super::*;
    #[test]
    fn incomplete_stderr_and_read_failure() {
        let mut logs = Vec::new();
        read_stderr(std::io::Cursor::new(b"Bearer synthetic-test-value"), |s| {
            logs.push(s)
        })
        .unwrap();
        assert_eq!(logs, ["[redacted]"]);
        struct Failed;
        impl Read for Failed {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("unreadable pipe"))
            }
        }
        assert_eq!(
            read_stderr(Failed, |_| {}).unwrap_err().code(),
            "SIDECAR_STDERR"
        );
    }
}
