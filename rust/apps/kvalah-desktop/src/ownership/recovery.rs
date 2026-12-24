//! Durable boundary between the Worker grant and the first poll of work.
//! Normal recovery requires a retained Windows job. A separate debug-only lab
//! path verifies a controller-pinned, operation-bound full boot boundary.
//! The record is not a bearer token. A pid, a heartbeat and a session id alone
//! are never termination proof.
#[cfg(any(test, all(windows, debug_assertions)))]
pub(crate) mod boot;
use super::{Domain, Fence, Workload, budget, domain::Identity, write};
use serde::{Deserialize, Serialize};
use std::io;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Reserved,
    Dispatching,
    Running,
    Reconciled,
    Settled,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tree {
    session: [u8; 16],
    supervisor: (u32, u64),
    root: (u32, u64),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Operation {
    pub(super) operation: [u8; 16],
    pub(super) resource: Identity,
    pub(super) source: String,
    pub(super) mark: (u32, u64),
    pub(super) generation: u64,
    pub(super) workload: Workload,
    pub(super) phase: Phase,
    pub(super) crash_ms: Option<u64>,
    started: u64,
    tree: Option<Tree>,
}

fn nonce() -> io::Result<[u8; 16]> {
    let mut a = [0; 16];
    getrandom::fill(&mut a).map_err(|_| invalid())?;
    Ok(a)
}
fn invalid() -> io::Error {
    io::Error::other("RESOURCE_QUIESCENCE_UNCONFIRMED")
}

impl Operation {
    pub(super) fn reserve(
        dir: &Domain,
        source: &str,
        generation: u64,
        workload: Workload,
    ) -> io::Result<Self> {
        #[cfg(windows)]
        let tree = windows::session()?;
        #[cfg(not(windows))]
        let tree = None;
        Ok(Self {
            operation: nonce()?,
            resource: dir.id,
            source: source.into(),
            mark: budget::mark(dir, source)?,
            started: budget::now()?,
            generation,
            workload,
            phase: Phase::Reserved,
            crash_ms: None,
            tree,
        })
    }

    fn validate(&self, dir: &Domain, f: &Fence) -> io::Result<()> {
        let lanes = f.worker_lanes.ok_or_else(invalid)?;
        if self.resource != dir.id
            || f.profile != Some(dir.id)
            || self.generation == 0
            || self.generation > f.generation
            || lanes.version != 1
            || lanes.compute != Some((self.workload, self.generation))
            || f.owner != Some(self.workload)
            || !matches!(self.workload, Workload::Training | Workload::Evaluation)
            || f.provider_dispatch.is_some()
            || f.provider_execution.is_some()
            || f.local_transfer_pid.is_some()
            || self.source.is_empty()
            || self.operation == [0; 16]
        {
            return Err(invalid());
        }
        Ok(())
    }
}

fn transition(dir: &Domain, f: &mut Fence, to: Phase) -> io::Result<()> {
    let op = f.recovery.as_ref().ok_or_else(invalid)?;
    op.validate(dir, f)?;
    let allowed = matches!(
        (op.phase, to),
        (Phase::Reserved, Phase::Dispatching | Phase::Reconciled)
            | (Phase::Dispatching, Phase::Running | Phase::Reconciled)
            | (Phase::Running, Phase::Reconciled)
            | (Phase::Reconciled, Phase::Settled)
    );
    if !allowed {
        return Err(invalid());
    }
    f.recovery.as_mut().ok_or_else(invalid)?.phase = to;
    write(dir, f)
}

pub(super) fn dispatch(dir: &Domain, f: &mut Fence, g: u64) -> io::Result<()> {
    if f.recovery.as_ref().is_none_or(|op| op.generation != g) {
        return Err(invalid());
    }
    transition(dir, f, Phase::Dispatching)?;
    // Running means "may run". No user work has been polled at either write.
    transition(dir, f, Phase::Running)
}

pub(super) fn complete(dir: &Domain, f: &mut Fence, g: u64) -> io::Result<()> {
    let op = f.recovery.as_ref().ok_or_else(invalid)?;
    if op.generation != g || op.phase != Phase::Running {
        return Err(invalid());
    }
    transition(dir, f, Phase::Reconciled)?;
    settle(dir, f)
}

fn settle(dir: &Domain, f: &mut Fence) -> io::Result<()> {
    let op = f.recovery.as_ref().ok_or_else(invalid)?;
    op.validate(dir, f)?;
    if !matches!(op.phase, Phase::Reconciled | Phase::Settled) {
        return Err(invalid());
    }
    budget::receipt(dir, op)?;
    if op.phase != Phase::Settled {
        transition(dir, f, Phase::Settled)?
    }
    Ok(())
}

pub(super) fn resume(dir: &Domain, f: &mut Fence) -> io::Result<()> {
    resume_after_settlement(dir, f, || {})
}

fn resume_after_settlement(dir: &Domain, f: &mut Fence, settled: impl FnOnce()) -> io::Result<()> {
    let Some(op) = f.recovery.as_ref() else {
        return Ok(());
    };
    op.validate(dir, f)?;
    // A transfer can share the lock. Never infer its death from a compute receipt.
    if f.worker_lanes.is_some_and(|l| l.transfer.is_some()) {
        return Err(invalid());
    }
    match op.phase {
        Phase::Reserved => transition(dir, f, Phase::Reconciled)?,
        Phase::Dispatching | Phase::Running => return Err(invalid()),
        Phase::Reconciled | Phase::Settled => {}
    }
    settle(dir, f)?;
    settled();
    f.recovered_generation = Some(f.generation);
    f.worker_lanes = None;
    f.recovery = None;
    f.owner = None;
    write(dir, f)
}

#[cfg(windows)]
pub(crate) mod windows {
    use super::*;
    use crate::ownership::load;
    use kvalah_platform::{OwnedProcess, current_process_birth};
    use kvalah_storage::Directory;
    use std::{
        path::Path,
        process::Command,
        time::{Duration, Instant},
    };

    const SESSION: &str = "KVALAH_DESKTOP_OWNED_TREE_V1";

    pub(crate) fn attached() -> io::Result<bool> {
        Ok(session()?.is_some())
    }
    #[cfg(feature = "memory-transfer-lab")]
    pub(crate) fn require_verified_parent() -> io::Result<()> {
        let tree = session()?.ok_or_else(invalid)?;
        kvalah_platform::check_supervised_parent(tree.supervisor)
    }
    pub(super) fn session() -> io::Result<Option<Tree>> {
        let Some(value) = std::env::var_os(SESSION) else {
            return Ok(None);
        };
        let (session, supervisor) = serde_json::from_str(value.to_str().ok_or_else(invalid)?)?;
        Ok(Some(Tree {
            session,
            supervisor,
            root: (std::process::id(), current_process_birth()?),
        }))
    }

    pub(crate) fn preview(path: &Path) -> io::Result<()> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg(path).arg("--preview-http");
        supervise(path, cmd).and_then(|ok| {
            if ok {
                Ok(())
            } else {
                Err(io::Error::other("supervised preview exited with failure"))
            }
        })
    }

    pub(crate) fn guardian(path: &Path, role: &str, cut: u64) -> io::Result<()> {
        if guardian_outcome(path, role, cut)? {
            Ok(())
        } else {
            Err(io::Error::other("compute stage interrupted"))
        }
    }

    /// Ok(false) means the observed root failed but its job is empty and
    /// any matching recovery record has been settled by this supervisor.
    pub(crate) fn guardian_outcome(path: &Path, role: &str, cut: u64) -> io::Result<bool> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg(path)
            .arg("--pair-compute")
            .arg(role)
            .arg(cut.to_string());
        supervise(path, cmd)
    }

    #[cfg(debug_assertions)]
    pub(crate) fn physical(path: &Path, args: &[std::ffi::OsString]) -> io::Result<bool> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg(path).arg("--owned-physical-stage").args(args);
        supervise(path, cmd)
    }

    pub(crate) fn supervise(path: &Path, cmd: Command) -> io::Result<bool> {
        supervise_with_recovery(path, cmd, |_, _, _| Ok(()))
    }

    pub(crate) fn supervise_with_recovery(
        path: &Path,
        cmd: Command,
        reconcile: impl FnOnce(&Directory, u64, Option<Duration>) -> io::Result<()>,
    ) -> io::Result<bool> {
        supervise_with_observations(path, cmd, reconcile, |_, _, _, _| {})
    }

    pub(crate) fn supervise_with_observations(
        path: &Path,
        mut cmd: Command,
        reconcile: impl FnOnce(&Directory, u64, Option<Duration>) -> io::Result<()>,
        mut observe: impl FnMut(&'static str, u32, Option<u64>, Option<bool>),
    ) -> io::Result<bool> {
        let supervisor = (std::process::id(), current_process_birth()?);
        let session = nonce()?;
        cmd.env(SESSION, serde_json::to_string(&(session, supervisor))?);
        let started = Instant::now();
        let mut child = OwnedProcess::spawn(cmd)?;
        let tree = Tree {
            session,
            supervisor,
            root: (child.id().ok_or_else(invalid)?, child.process_birth()?),
        };
        let exit = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            std::thread::sleep(Duration::from_millis(40));
        };
        observe("terminal", tree.root.0, None, Some(exit.success()));
        let drained = child.drain_after_exit(Duration::from_secs(8))?;
        let job_lifetime = started.elapsed();
        observe("quiescent", tree.root.0, None, None);
        let dir = Domain::open(Directory::open(path).map_err(io::Error::other)?)?;
        let lock = dir.lock_file(".resource-lock").map_err(io::Error::other)?;
        lock.try_lock().map_err(|_| invalid())?;
        let mut f = load(&dir)?;
        let Some(op) = f.recovery.as_ref() else {
            return Ok(exit.success());
        };
        op.validate(&dir, &f)?;
        if op.tree != Some(tree) || f.worker_lanes.is_some_and(|l| l.transfer.is_some()) {
            return Err(invalid());
        }
        let generation = op.generation;
        reconcile(
            &dir,
            generation,
            (op.phase != Phase::Reserved).then_some(job_lifetime),
        )?;
        if matches!(op.phase, Phase::Dispatching | Phase::Running) {
            let elapsed = budget::now()?
                .checked_sub(op.started)
                .ok_or_else(invalid)?
                .max(1);
            f.recovery.as_mut().ok_or_else(invalid)?.crash_ms = Some(elapsed);
            transition(&dir, &mut f, Phase::Reconciled)?;
        }
        resume_after_settlement(&dir, &mut f, || {
            observe("settled", tree.root.0, Some(generation), None);
        })?;
        drop(lock);
        observe("release", tree.root.0, Some(generation), None);
        eprintln!(
            "{}",
            serde_json::json!({"event":"owned_worker_reconciled","generation":generation,
             "tree_empty":true,"drained":drained,"exit_success":exit.success()})
        );
        Ok(exit.success())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ownership::{Lease, WorkerOwnership, load};
    use kvalah_storage::Directory;
    use kvalah_worker::ExecutionPermit;
    fn path_domain(path: &std::path::Path) -> Domain {
        Domain::open(Directory::open(path).unwrap()).unwrap()
    }
    #[test]
    fn predispatch_crash_recovers_but_unknown_dispatch_does_not() {
        for work in [Workload::Training, Workload::Evaluation] {
            let tmp = kvalah_platform::private_tempdir().unwrap();
            let path = tmp.path();
            let worker = WorkerOwnership::with_source(path.into(), Some("test".into()));
            let reserved = worker.take(work).unwrap();
            assert!(Lease::take(path, work).is_err());
            drop(reserved);
            drop(worker);
            let worker = WorkerOwnership::with_source(path.into(), Some("test".into()));
            let mut active = worker.take(work).unwrap();
            assert_eq!(active.generation, 2);
            active.before_dispatch().unwrap();
            assert!(active.before_dispatch().is_err());
            drop(active);
            drop(worker);
            assert!(Lease::take(path, work).is_err());
            let dir = path_domain(path);
            let mut f = load(&dir).unwrap();
            assert!(complete(&dir, &mut f, 1).is_err());
            assert!(resume(&dir, &mut f).is_err());
        }
    }

    #[test]
    fn lost_receipt_ack_does_not_bill_recorded_work_twice() {
        let tmp = kvalah_platform::private_tempdir().unwrap();
        let path = tmp.path();
        let worker = WorkerOwnership::with_source(path.into(), Some("test".into()));
        let mut active = worker.take(Workload::Training).unwrap();
        active.before_dispatch().unwrap();
        drop(active);
        drop(worker);
        let dir = path_domain(path);
        let mut f = load(&dir).unwrap();
        let account = budget::Account(path.into(), "test".into());
        use kvalah_governor::{DeviceBudget, Ledger};
        assert_eq!(account.charge_wall(&Ledger::default(), 47), Some(47));
        f.recovery.as_mut().unwrap().crash_ms = Some(100);
        transition(&dir, &mut f, Phase::Reconciled).unwrap();
        budget::receipt(&dir, f.recovery.as_ref().unwrap()).unwrap();
        let mut altered = load(&dir).unwrap();
        altered.recovery.as_mut().unwrap().generation += 1;
        assert!(resume(&dir, &mut altered).is_err());
        let next = Lease::take(path, Workload::Evaluation).unwrap();
        assert_eq!(next.fence.generation, 2);
        assert_eq!(account.wall_used(&Ledger::default()), Some(100));
        next.quiesced().unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn supervised_process_fixture() {
        let Some(path) = std::env::var_os("KVALAH_TREE_CRASH_TEST_039") else {
            return;
        };
        let path = std::path::PathBuf::from(path);
        crate::profile(&path).unwrap();
        let worker = WorkerOwnership::with_source(path.clone(), Some("test".into()));
        let mut permit = worker.take(Workload::Training).unwrap();
        permit.before_dispatch().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "ownership::recovery::tests::owned_descendant"])
            .spawn()
            .unwrap();
        for _ in 0..500 {
            if path.join("child-ready").exists() {
                std::process::exit(19)
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("no nested child")
    }
    #[cfg(windows)]
    #[test]
    fn owned_descendant() {
        let Some(path) = std::env::var_os("KVALAH_TREE_CRASH_TEST_039") else {
            return;
        };
        let path = crate::profile(std::path::Path::new(&path)).unwrap();
        std::fs::write(path.join("child-ready"), "ready").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
    #[cfg(windows)]
    #[test]
    fn held_job_drains_live_descendant_before_new_generation() {
        let tmp = kvalah_platform::private_tempdir().unwrap();
        let path = tmp.path();
        std::fs::write(path.join(".kvalah-desktop-lab"), crate::PROTOCOL).unwrap();
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "ownership::recovery::tests::supervised_process_fixture",
            "--nocapture",
        ])
        .env("KVALAH_TREE_CRASH_TEST_039", path);
        assert!(!windows::supervise(path, cmd).unwrap());
        assert!(path.join("child-ready").exists());
        let l = Lease::take(path, Workload::Training).unwrap();
        assert_eq!(l.fence.recovered_generation, Some(1));
        assert_eq!(l.fence.generation, 2);
        l.quiesced().unwrap();
    }
}
