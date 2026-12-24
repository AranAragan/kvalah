use kvalah_python::{Config, Supervisor};
use serde_json::json;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant},
};

const DESCENDANT: &str = r#"
import json,os,subprocess,time
def note(stage):
    with open("descendant-progress.log","a",encoding="utf-8") as log:
        print(time.monotonic_ns(),stage,file=log)
request=json.loads(input())
note("request received")
with open("grandchild-fixture.json",encoding="utf-8") as config:
    fixture=json.load(config)
env=os.environ.copy()
env["KVALAH_RUST02_DESCENDANT_FIXTURE"]="1"
child=subprocess.Popen([fixture,"--ignored","--exact",
    "owned_process_grandchild_fixture","--nocapture"],
    env=env,stdin=subprocess.DEVNULL,stdout=subprocess.PIPE,text=True)
note("grandchild spawned")
expected=f"kvalah-job-ready:{child.pid}"
for line in child.stdout:
    if line.strip()==expected:
        break
else:
    raise RuntimeError(f"test grandchild exited before its PID acknowledgement: {child.wait()}")
if child.poll() is not None:
    raise RuntimeError("test grandchild exited after its PID acknowledgement")
child.stdout.close()
note("grandchild acknowledged")
print(json.dumps({"id":request["id"],"type":"result","data":child.pid}),flush=True)
time.sleep(60)
"#;

fn descendant_fixture() -> (tempfile::TempDir, Config) {
    let (tmp, config) = fixture(DESCENDANT);
    let program = serde_json::to_vec(&std::env::current_exe().unwrap()).unwrap();
    fs::write(config.python_root.join("grandchild-fixture.json"), program).unwrap();
    (tmp, config)
}

fn descendant_progress(root: &Path) -> String {
    fs::read_to_string(root.join("descendant-progress.log")).unwrap_or_default()
}

#[test]
#[ignore = "grandchild launched only by the process containment fixtures"]
fn owned_process_grandchild_fixture() {
    if std::env::var_os("KVALAH_RUST02_DESCENDANT_FIXTURE").as_deref()
        != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    // The test harness may have written its own prefix on the current line.
    println!("\nkvalah-job-ready:{}", std::process::id());
    std::io::stdout().flush().unwrap();
    let stop = Path::new("after-stop");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !stop.is_file() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if stop.is_file() {
        fs::write("leaked", "bad").unwrap();
    }
}

#[cfg(windows)]
#[test]
fn abrupt_parent_is_reaped_by_windows_job() {
    if let Some(root) = std::env::var_os("KVALAH_RUST02_CRASH_FIXTURE") {
        let root = PathBuf::from(root);
        let mut config = Config::new(python(), root.clone());
        config.test_backend = true;
        let owner = spawn_ready_fixture(config);
        let ready = owner.call("probe", json!({}), WAIT);
        if let Err(error) = ready {
            let cleanup = owner.shutdown(Duration::ZERO);
            panic!(
                "abrupt fixture readiness: {error}; cleanup: {cleanup:?}; stderr: {:?}; progress: {}",
                owner.take_logs(),
                descendant_progress(&root)
            );
        }
        let pid = ready.unwrap().as_u64().expect("positive child PID");
        assert!(pid > 0);
        fs::write(root.join("ready.tmp"), pid.to_string()).unwrap();
        fs::rename(root.join("ready.tmp"), root.join("ready")).unwrap();
        // Returning from this fixture would allow the supervisor's normal Drop path.
        thread::sleep(Duration::from_secs(20));
        drop(owner);
        panic!("supervisor fixture was not terminated by its parent");
    }
    let (_tmp, cfg) = descendant_fixture();
    let root = cfg.python_root;
    let mut parent = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "abrupt_parent_is_reaped_by_windows_job",
            "--nocapture",
        ])
        .env("KVALAH_RUST02_CRASH_FIXTURE", &root)
        .env("KVALAH_RUST02_PYTHON", &cfg.python)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + FIXTURE_STARTUP + 2 * WAIT;
    let marker = root.join("ready");
    while !marker.is_file() && Instant::now() < deadline && parent.try_wait().unwrap().is_none() {
        thread::sleep(Duration::from_millis(10));
    }
    let ready = marker.is_file();
    let early_exit = parent.try_wait().unwrap();
    if early_exit.is_none() {
        parent.kill().unwrap();
    }
    let outcome = parent.wait_with_output().unwrap();
    assert!(
        ready && early_exit.is_none(),
        "Windows crash fixture readiness: ready={ready}; module_entered={}; early_exit={early_exit:?}; stderr: {}; progress: {}",
        root.join(FIXTURE_READY).is_dir(),
        String::from_utf8_lossy(&outcome.stderr),
        descendant_progress(&root)
    );
    assert_descendant_reaped(&root, Duration::from_millis(1450));
}

const WAIT: Duration = Duration::from_secs(5);
const FIXTURE_STARTUP: Duration = Duration::from_secs(10);
const FIXTURE_READY: &str = "python-fixture-entered";

fn python() -> PathBuf {
    if let Some(p) = std::env::var_os("KVALAH_RUST02_PYTHON") {
        return p.into();
    }
    let tool = if cfg!(windows) { "python" } else { "python3" };
    let out = Command::new(tool)
        .args(["-c", "import sys;print(sys.executable)"])
        .output()
        .unwrap();
    assert!(out.status.success());
    PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
}
// Descriptor-loss injections must run in the process that owns both pipe endpoints.
// A Windows venv launcher itself holds another copy until its interpreter exits.
fn direct_python(configured: &Path) -> PathBuf {
    let result = Command::new(configured)
        .args([
            "-I",
            "-S",
            "-c",
            "import json,sys;print(json.dumps(sys._base_executable))",
        ])
        .output()
        .unwrap();
    assert!(result.status.success());
    let path: PathBuf = serde_json::from_slice(&result.stdout).unwrap();
    assert!(path.is_absolute() && path.is_file());
    path
}
fn fixture(script: &str) -> (tempfile::TempDir, Config) {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("проверка").join("kvalah_compute");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("__init__.py"), "").unwrap();
    fs::write(
        pkg.join("sidecar.py"),
        format!("import os as _fixture_os\n_fixture_os.mkdir({FIXTURE_READY:?})\n{script}"),
    )
    .unwrap();
    let mut config = Config::new(python(), pkg.parent().unwrap().into());
    config.test_backend = true;
    (tmp, config)
}

// Start the request clock only after the real interpreter enters the fixture.
// This marker is local to the test and never enables or replaces a protocol reply.
fn spawn_ready_fixture(config: Config) -> Supervisor {
    let marker = config.python_root.join(FIXTURE_READY);
    if marker.is_dir() {
        fs::remove_dir(&marker).unwrap();
    }
    let started = Instant::now();
    let sidecar = Supervisor::spawn(config).unwrap();
    let spawned = started.elapsed();
    let deadline = started + FIXTURE_STARTUP;
    loop {
        let elapsed = started.elapsed();
        if marker.is_dir() && elapsed <= FIXTURE_STARTUP {
            eprintln!(
                "Python fixture PID {}: spawned {spawned:?}, entered module {elapsed:?}",
                sidecar.pid()
            );
            return sidecar;
        }
        if Instant::now() >= deadline {
            let cleanup = sidecar.shutdown(Duration::ZERO);
            panic!(
                "Python fixture module did not start: PID {}, spawned {spawned:?}, observed {elapsed:?}, cleanup: {cleanup:?}, stderr: {:?}",
                sidecar.pid(),
                sidecar.take_logs()
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(windows)]
fn wait_file(path: &Path) -> bool {
    let start = Instant::now();
    while !path.is_file() && start.elapsed() < WAIT {
        thread::sleep(Duration::from_millis(10));
    }
    path.is_file()
}

fn assert_descendant_reaped(root: &Path, within: Duration) {
    let leaked = root.join("leaked");
    assert!(!leaked.exists());
    fs::write(root.join("after-stop"), "").unwrap();
    let deadline = Instant::now() + within;
    while Instant::now() < deadline && !leaked.exists() {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!leaked.exists(), "owned descendant survived termination");
}

#[test]
fn launch_and_capability_boundaries() {
    let (_tmp, mut config) = fixture("pass");
    config.python = PathBuf::from("python");
    assert_eq!(
        Supervisor::spawn(config.clone()).err().unwrap().code(),
        "SETUP_REQUIRED"
    );
    config.python = std::env::current_exe().unwrap();
    assert_eq!(
        Supervisor::spawn(config).err().unwrap().code(),
        "SETUP_REQUIRED"
    );
    let (_tmp, cfg) = fixture("import time;time.sleep(60)");
    let s = Supervisor::spawn(cfg).unwrap();
    assert_eq!(
        s.begin("train", json!({})).err().unwrap().code(),
        "FORBIDDEN"
    );
    assert_eq!(
        s.begin("probe", json!({"id":"c2"})).err().unwrap().code(),
        "FORBIDDEN"
    );
    assert_eq!(
        s.begin("tokenize", json!({})).err().unwrap().code(),
        "FORBIDDEN"
    );
    s.shutdown(Duration::ZERO).unwrap();
}
#[test]
fn malformed_truncated_and_failed_output() {
    for (script, code) in [
        (
            "import sys;sys.stdin.readline();sys.stdout.buffer.write(b'\\xff\\n');sys.stdout.flush()",
            "SIDECAR_ENCODING",
        ),
        ("input();print('{bad')", "INVALID_SCHEMA"),
        (
            "import sys;input();sys.stdout.write('{')",
            "SIDECAR_TRUNCATED",
        ),
        ("input();print('x'*(256*1024+1))", "TOO_LARGE"),
        ("input();raise SystemExit(7)", "SIDECAR_EXIT"),
    ] {
        let (_tmp, cfg) = fixture(script);
        let s = spawn_ready_fixture(cfg);
        assert_eq!(s.call("probe", json!({}), WAIT).unwrap_err().code(), code);
        s.shutdown(Duration::ZERO).unwrap();
    }
}

#[test]
fn closed_stdout_rejects_active_request() {
    let (_tmp, mut cfg) = fixture("import os,time;input();os.close(1);time.sleep(60)");
    cfg.python = direct_python(&cfg.python);
    let s = Supervisor::spawn(cfg).unwrap();
    assert_eq!(
        s.call("probe", json!({}), WAIT).unwrap_err().code(),
        "SIDECAR_EXIT"
    );
    s.shutdown(Duration::ZERO).unwrap();
}

#[test]
fn repeated_probe_release_and_eof_at_shutdown() {
    // Use the real interpreter and sidecar argv, matching the matrix command
    // sequence. EOF may arrive before this process has a waitable exit status.
    let (_tmp, cfg) = fixture(
        r#"
import json, os, sys
for line in sys.stdin:
    command = json.loads(line)
    if command["cmd"] == "shutdown":
        os.close(1)
        break
    result = {"backend": "mock-fixture"} if command["cmd"] == "probe" else {"resident": False}
    print(json.dumps({"type": "result", "id": command["id"], "data": result}), flush=True)
"#,
    );
    for round in 0..8 {
        let s = spawn_ready_fixture(cfg.clone());
        s.call("probe", json!({"backend":"mock"}), WAIT).unwrap();
        for _ in 0..13 {
            assert_eq!(
                s.call("release_model", json!({}), WAIT).unwrap(),
                json!({"resident":false})
            );
        }
        s.shutdown(Duration::from_secs(2))
            .unwrap_or_else(|e| panic!("round {round}, shutdown: {e}"));
        s.shutdown(Duration::ZERO).unwrap();
    }
}

#[test]
fn broken_stdin_rejects_next_request() {
    let (_tmp, mut cfg) = fixture(
        r#"
import os,sys,json,time
request=json.loads(input())
os.close(0)
print(json.dumps({"id":request["id"],"type":"result","data":1}),flush=True)
time.sleep(60)
"#,
    );
    cfg.python = direct_python(&cfg.python);
    let s = Supervisor::spawn(cfg).unwrap();
    assert_eq!(s.call("probe", json!({}), WAIT).unwrap(), 1);
    assert_eq!(
        s.call("probe", json!({}), WAIT).unwrap_err().code(),
        "SIDECAR_EXIT"
    );
    s.shutdown(Duration::ZERO).unwrap();
}

#[cfg(windows)]
#[test]
fn windows_venv_redirector_retains_handles_until_deadline() {
    let (tmp, mut cfg) = fixture(
        r#"
import json,os,subprocess,sys,time
from pathlib import Path
input()
child=subprocess.Popen([sys._base_executable,"-I","-S","-c","import time;time.sleep(30)"],
                       stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
os.close(0)
os.close(1)
Path('pids.tmp').write_text(json.dumps([os.getpid(),child.pid]),encoding='ascii')
os.replace('pids.tmp','pids')
time.sleep(30)
"#,
    );
    let direct = direct_python(&cfg.python);
    let venv = tmp.path().join("venv");
    assert!(
        Command::new(&direct)
            .args(["-I", "-m", "venv", "--without-pip"])
            .arg(&venv)
            .status()
            .unwrap()
            .success()
    );
    cfg.python = venv.join("Scripts/python.exe");
    assert_eq!(
        direct_python(&cfg.python).canonicalize().unwrap(),
        direct.canonicalize().unwrap()
    );
    let pids_file = cfg.python_root.join("pids");
    let s = Supervisor::spawn(cfg).unwrap();
    let pending = s.begin("probe", json!({})).unwrap();
    wait_file(&pids_file);
    let mut pids: Vec<u32> = serde_json::from_slice(&fs::read(&pids_file).unwrap()).unwrap();
    assert_eq!(pids.len(), 2);
    assert_ne!(
        s.pid(),
        pids[0],
        "expected Windows venv redirector and separate interpreter"
    );
    pids.push(s.pid());
    let started = Instant::now();
    assert_eq!(
        pending.wait(Duration::from_millis(200)).unwrap_err().code(),
        "SIDECAR_TIMEOUT"
    );
    s.shutdown(Duration::ZERO).unwrap();
    assert!(started.elapsed() < WAIT);
    // Query only SYNCHRONIZE permission. A signalled or gone process has exited.
    let observe = r#"
import ctypes,ctypes.wintypes as w,sys
k=ctypes.WinDLL('kernel32',use_last_error=True)
k.OpenProcess.argtypes=[w.DWORD,w.BOOL,w.DWORD]; k.OpenProcess.restype=w.HANDLE
k.WaitForSingleObject.argtypes=[w.HANDLE,w.DWORD]; k.WaitForSingleObject.restype=w.DWORD
k.CloseHandle.argtypes=[w.HANDLE]
for arg in sys.argv[1:]:
 h=k.OpenProcess(0x00100000,False,int(arg))
 if h:
  try: assert k.WaitForSingleObject(h,0)==0
  finally: k.CloseHandle(h)
 else: assert ctypes.get_last_error()==87
"#;
    assert!(
        Command::new(direct)
            .args(["-I", "-S", "-c", observe])
            .args(pids.iter().map(u32::to_string))
            .status()
            .unwrap()
            .success()
    );
}
#[test]
fn request_mapping_events_redaction_environment() {
    let (_tmp, cfg) = fixture(
        r#"
import json,sys,os
a,b=[json.loads(input()) for _ in range(2)]
print("Bearer synthetic-value-for-test",file=sys.stderr,flush=True)
for x in [{"type":"result","id":"unknown","data":99},{"type":"progress","id":a["id"],"file":"Тест"},
 {"type":"result","id":b["id"],"data":2},{"type":"result","id":b["id"],"data":99},
 {"type":"result","id":a["id"],"data":{"threads":os.getenv("OMP_NUM_THREADS"),"utf8":os.getenv("PYTHONUTF8"),"offline":os.getenv("HF_HUB_OFFLINE"),"gpu":os.getenv("CUDA_VISIBLE_DEVICES"),"secret":os.getenv("KVALAH_TEST_SECRET")}}]:
 print(json.dumps(x,ensure_ascii=False),flush=True)
input()
"#,
    );
    let cmd = spawn_ready_fixture(cfg);
    let a = cmd.begin("probe", json!({})).unwrap();
    let b = cmd.begin("probe", json!({})).unwrap();
    assert_eq!(b.wait(WAIT).unwrap(), 2);
    assert_eq!(
        a.wait(WAIT).unwrap(),
        json!({"threads":"1","utf8":"1","offline":"1","gpu":"","secret":null})
    );
    let events = cmd.take_events();
    assert_eq!(events[0]["file"], "Тест");
    cmd.shutdown(WAIT).unwrap();
    let logs = cmd.take_logs().join(" ");
    assert!(logs.contains("[redacted]"));
    assert!(!logs.contains("synthetic-value"));
}
#[test]
fn bounded_queue_timeout_cancellation_shutdown() {
    for operation in ["cancel", "shared_cancel", "timeout", "shutdown"] {
        let (_tmp, cfg) = fixture("import time;time.sleep(60)");
        let s = Supervisor::spawn(cfg).unwrap();
        let mut reqs: Vec<_> = (0..32)
            .map(|_| s.begin("probe", json!({})).unwrap())
            .collect();
        assert_eq!(
            s.begin("probe", json!({})).err().unwrap().code(),
            "BACKPRESSURE"
        );
        let start = Instant::now();
        let first = reqs.pop().unwrap();
        match operation {
            "cancel" => first.cancel(),
            "shared_cancel" => assert_eq!(
                first
                    .wait_cancel(WAIT, &AtomicBool::new(true))
                    .unwrap_err()
                    .code(),
                "CANCELLED"
            ),
            "timeout" => assert_eq!(
                first.wait(Duration::from_millis(15)).unwrap_err().code(),
                "SIDECAR_TIMEOUT"
            ),
            _ => {
                s.shutdown(Duration::from_millis(15)).unwrap();
                assert!(first.wait(WAIT).is_err());
            }
        }
        assert!(reqs.pop().unwrap().wait(WAIT).is_err());
        s.shutdown(Duration::ZERO).unwrap();
        assert!(start.elapsed() < WAIT);
    }
}
#[test]
fn descendants_and_unrelated_processes() {
    let (_tmp, cfg) = descendant_fixture();
    let root = cfg.python_root.clone();
    let python = cfg.python.clone();
    let s = spawn_ready_fixture(cfg);
    let mut unrelated = Command::new(python)
        .args([
            "-I",
            "-S",
            "-c",
            "import sys; assert sys.stdin.readline().strip() == 'continue'",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let ready = s.call("probe", json!({}), WAIT);
    let stopped = s.shutdown(Duration::from_millis(10));
    let unrelated_ack = unrelated.stdin.take().unwrap().write_all(b"continue\n");
    let unrelated_exit = unrelated.wait_with_output().unwrap().status;
    let pid = ready.unwrap_or_else(|e| {
        panic!(
            "Descendant readiness: {e}; cleanup: {stopped:?}; stderr: {:?}; progress: {}",
            s.take_logs(),
            descendant_progress(&root)
        )
    });
    assert!(pid.as_u64().is_some_and(|value| value > 0));
    stopped.unwrap();
    unrelated_ack.unwrap();
    assert!(unrelated_exit.success());
    assert_descendant_reaped(&root, Duration::from_millis(950));
}
