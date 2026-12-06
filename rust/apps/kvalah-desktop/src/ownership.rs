//! Host-wide execution exclusion underneath the existing workload admission.
//! EOF before quiescence preserves an unconfirmed owner across process crashes.
use kvalah_inference::provider::LocalExecution;
use kvalah_scheduler::Workload;
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::TryLockError;
use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Fence {
    generation: u64,
    owner: Option<Workload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_transfer_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovered_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_execution: Option<LocalExecution>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RetainedExecution {
    generation: u64,
    owner: Workload,
    pub provider: LocalExecution,
}

pub struct Lease {
    directory: Directory,
    _lock: std::fs::File,
    fence: Fence,
}

impl Lease {
    /// Shares exactly the same lock and durable generation record as CLI callers.
    pub fn take(path: &Path, workload: Workload) -> io::Result<Self> {
        Self::take_inner(path, workload, None)
    }

    pub fn take_reconciled(
        path: &Path,
        workload: Workload,
        previous: RetainedExecution,
    ) -> io::Result<Self> {
        Self::take_inner(path, workload, Some(previous))
    }

    fn take_inner(
        path: &Path,
        workload: Workload,
        reconciled: Option<RetainedExecution>,
    ) -> io::Result<Self> {
        let directory = Directory::open(path).map_err(io::Error::other)?;
        let lock = directory
            .lock_file(".resource-lock")
            .map_err(io::Error::other)?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => io::Error::new(io::ErrorKind::WouldBlock, "RESOURCE_BUSY"),
            TryLockError::Error(error) => error,
        })?;
        let mut fence = load(&directory)?;
        if let Some(previous) = reconciled {
            if retained(&fence) != Some(previous) {
                return Err(io::Error::other("RESOURCE_QUIESCENCE_UNCONFIRMED"));
            }
            fence.recovered_generation = Some(previous.generation);
        } else {
            reconcile_local_transfer(&mut fence)?;
        }
        fence.generation = fence
            .generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("ownership generation exhausted"))?;
        fence.owner = Some(workload);
        // This in-process lane does not launch a child. The CLI ownership
        // bridge intentionally never writes a recoverable local process.
        fence.local_transfer_pid = (workload == Workload::ModelTransfer).then(std::process::id);
        fence.provider_execution = None;
        write(&directory, &fence)?;
        Ok(Self {
            directory,
            _lock: lock,
            fence,
        })
    }

    pub fn quiesced(mut self) -> io::Result<()> {
        self.fence.owner = None;
        self.fence.local_transfer_pid = None;
        self.fence.provider_execution = None;
        write(&self.directory, &self.fence)
    }

    pub fn record_execution(&mut self, proof: Option<LocalExecution>) -> io::Result<()> {
        if self.fence.provider_execution != proof {
            self.fence.provider_execution = proof;
            write(&self.directory, &self.fence)?;
        }
        Ok(())
    }

    pub fn execution(&self) -> Option<LocalExecution> {
        self.fence.provider_execution
    }
}

pub fn retained_execution(path: &Path) -> io::Result<Option<RetainedExecution>> {
    let directory = Directory::open(path).map_err(io::Error::other)?;
    Ok(retained(&load(&directory)?))
}

fn retained(fence: &Fence) -> Option<RetainedExecution> {
    let owner = fence.owner?;
    if !matches!(owner, Workload::Inference | Workload::AgentTask) {
        return None;
    }
    Some(RetainedExecution {
        generation: fence.generation,
        owner,
        provider: fence.provider_execution?,
    })
}

fn reconcile_local_transfer(fence: &mut Fence) -> io::Result<()> {
    if fence.owner.is_none() {
        return Ok(());
    }
    if fence.owner == Some(Workload::ModelTransfer)
        && let Some(pid) = fence.local_transfer_pid
        && kvalah_platform::process_has_exited(pid)?
    {
        fence.recovered_generation = Some(fence.generation);
        return Ok(());
    }
    Err(io::Error::other("RESOURCE_QUIESCENCE_UNCONFIRMED"))
}

fn load(dir: &Directory) -> io::Result<Fence> {
    match dir
        .read("resource-ownership.json", 4096)
        .map_err(io::Error::other)?
    {
        None => Ok(Fence::default()),
        Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
    }
}

fn write(dir: &Directory, fence: &Fence) -> io::Result<()> {
    dir.replace("resource-ownership.json", &serde_json::to_vec(fence)?)
        .map_err(io::Error::other)
}

fn send(value: Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &value)?;
    out.write_all(b"\n")?;
    out.flush()
}
fn command(input: &mut impl BufRead) -> io::Result<Value> {
    let mut line = String::new();
    input.take(256).read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(io::Error::other("missing ownership acknowledgement"));
    }
    serde_json::from_str(&line).map_err(io::Error::other)
}
pub fn serve(path: &Path, workload: Workload) -> io::Result<()> {
    let dir = Directory::open(path).map_err(io::Error::other)?;
    let lock = dir.lock_file(".resource-lock").map_err(io::Error::other)?;
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(30) => {
                std::thread::sleep(Duration::from_millis(25))
            }
            Err(TryLockError::WouldBlock) => {
                send(json!({"error":"RESOURCE_BUSY"}))?;
                return Ok(());
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    let mut fence = load(&dir)?;
    if reconcile_local_transfer(&mut fence).is_err() {
        send(json!({"error":"RESOURCE_QUIESCENCE_UNCONFIRMED","generation":fence.generation}))?;
        return Ok(());
    }
    fence.generation = fence
        .generation
        .checked_add(1)
        .ok_or_else(|| io::Error::other("ownership generation exhausted"))?;
    let generation = fence.generation;
    let mut input = io::stdin().lock();
    send(json!({"state":"offered","generation":generation}))?;
    if command(&mut input)? != json!({"op":"accept","generation":generation}) {
        return Err(io::Error::other("invalid ownership acceptance"));
    }
    fence.owner = Some(workload);
    fence.local_transfer_pid = None;
    fence.provider_execution = None;
    write(&dir, &fence)?;
    send(json!({"state":"owned","generation":generation}))?;
    if command(&mut input)? != json!({"op":"quiesced","generation":generation}) {
        return Err(io::Error::other("unconfirmed resource owner"));
    }
    fence.owner = None;
    write(&dir, &fence)?;
    send(json!({"state":"released","generation":generation}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retained_execution_can_only_recover_its_own_generation() {
        let dir = kvalah_platform::private_tempdir().unwrap();
        let proof = serde_json::from_value(json!({
            "address":"127.0.0.1:1234","kind":"openai","pid":42,"created":10
        }))
        .unwrap();
        let mut first = Lease::take(dir.path(), Workload::Inference).unwrap();
        first.record_execution(Some(proof)).unwrap();
        drop(first);
        let retained = retained_execution(dir.path()).unwrap().unwrap();
        assert!(Lease::take(dir.path(), Workload::AgentTask).is_err());
        let mut second = Lease::take_reconciled(dir.path(), Workload::AgentTask, retained).unwrap();
        assert_eq!(second.fence.recovered_generation, Some(1));
        assert!(second.execution().is_none());
        second.record_execution(Some(proof)).unwrap();
        drop(second);
        assert!(Lease::take_reconciled(dir.path(), Workload::Inference, retained).is_err());
        let new = retained_execution(dir.path()).unwrap().unwrap();
        assert_eq!(new.generation, 2);
        Lease::take_reconciled(dir.path(), Workload::Inference, new)
            .unwrap()
            .quiesced()
            .unwrap();
        assert!(retained_execution(dir.path()).unwrap().is_none());
    }

    #[test]
    fn killed_transfer_owner_reconciles_without_clearing_live_or_unknown_owners() {
        const FIXTURE: &str = "KVALAH_OWNERSHIP_CRASH_TEST_DIRECTORY";
        if let Some(path) = std::env::var_os(FIXTURE) {
            let path = Path::new(&path);
            let claim = Lease::take(path, Workload::ModelTransfer).unwrap();
            std::fs::write(path.join("ready"), b"owned").unwrap();
            std::thread::sleep(Duration::from_secs(20));
            claim.quiesced().unwrap();
            return;
        }
        let dir = kvalah_platform::private_tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact","ownership::tests::killed_transfer_owner_reconciles_without_clearing_live_or_unknown_owners"])
            .env(FIXTURE,dir.path())
            .spawn().unwrap();
        let expires = Instant::now() + Duration::from_secs(5);
        let mark = dir.path().join("ready");
        while !mark.exists() && Instant::now() < expires {
            std::thread::sleep(Duration::from_millis(10));
        }
        let live = Lease::take(dir.path(), Workload::ModelTransfer)
            .err()
            .map(|error| error.kind());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(mark.exists());
        assert_eq!(live, Some(io::ErrorKind::WouldBlock));
        let after = Lease::take(dir.path(), Workload::ModelTransfer).unwrap();
        assert_eq!(after.fence.generation, 2);
        assert_eq!(after.fence.recovered_generation, Some(1));
        after.quiesced().unwrap();
        let unknown = Lease::take(dir.path(), Workload::Training).unwrap();
        drop(unknown);
        assert_eq!(
            Lease::take(dir.path(), Workload::ModelTransfer)
                .err()
                .unwrap()
                .to_string(),
            "RESOURCE_QUIESCENCE_UNCONFIRMED"
        );
    }
}
