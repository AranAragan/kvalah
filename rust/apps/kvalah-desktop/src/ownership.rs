//! Host-wide execution exclusion underneath the existing workload admission.
//! EOF before quiescence preserves an unconfirmed owner across process crashes.
pub(crate) mod budget;
mod domain;
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) mod lab;
#[cfg(feature = "memory-transfer-lab")]
pub(crate) mod lab_traffic;
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) mod limits;
pub(crate) mod recovery;
use domain::Domain;
use kvalah_inference::provider::{DispatchEvidence, LocalExecution};
use kvalah_scheduler::Workload;
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::TryLockError;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Fence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<domain::Identity>,
    generation: u64,
    owner: Option<Workload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_transfer_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovered_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_execution: Option<LocalExecution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_dispatch: Option<DispatchEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_lanes: Option<WorkerLanes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<recovery::Operation>,
}

/// Both slots are owned by one live Worker under the original profile lock.
/// A legacy executable cannot enter while this record has a live writer.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkerLanes {
    version: u8,
    compute: Option<(Workload, u64)>,
    transfer: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RetainedExecution {
    generation: u64,
    owner: Workload,
    proof: RetainedProof,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RetainedProof {
    Legacy(LocalExecution),
    Dispatch(DispatchEvidence),
}

impl RetainedProof {
    fn recovery(self) -> Recovery {
        match self {
            Self::Dispatch(DispatchEvidence::NotDispatched | DispatchEvidence::Terminal) => {
                Recovery::Acknowledged
            }
            Self::Legacy(instance) => Recovery::Process(instance, true),
            Self::Dispatch(evidence) => match evidence {
                DispatchEvidence::Intent(intent) | DispatchEvidence::Accepted(intent) => {
                    Recovery::from_intent(intent.instance, false)
                }
                DispatchEvidence::Observed(intent) => Recovery::from_intent(intent.instance, true),
                DispatchEvidence::CancellationPending { intent, observed } => {
                    Recovery::from_intent(intent.instance, observed)
                }
                _ => Recovery::Unknown,
            },
        }
    }
}

pub enum Recovery {
    Unknown,
    Acknowledged,
    Process(LocalExecution, bool),
}

impl Recovery {
    fn from_intent(instance: Option<LocalExecution>, observed: bool) -> Self {
        instance.map_or(Self::Unknown, |instance| Self::Process(instance, observed))
    }
}

impl RetainedExecution {
    pub fn recovery(self) -> Recovery {
        self.proof.recovery()
    }
}

// Diagnostics never grant ownership. A contended read is explicitly a
// post-failure observation: the owner may have changed while we sampled it.
fn fence_event(phase: &str, request: Option<Workload>, fence: Option<&Fence>) -> Value {
    let terminal = fence
        .and_then(|f| f.provider_dispatch)
        .map(|d| matches!(d, DispatchEvidence::Terminal));
    json!({"event":"ownership_observation","phase":phase,"request":request,
       "generation":fence.map(|f|f.generation),"owner":fence.and_then(|f|f.owner),
       "workerPhase":fence.and_then(|f| f.recovery.as_ref().map(|op|op.phase)),"workerLanes":fence.and_then(|f|f.worker_lanes),"providerTerminal":terminal,
       "unixMs":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|v|v.as_millis())})
}

fn observing() -> bool {
    std::env::var("KVALAH_OWNERSHIP_TRACE").as_deref() == Ok("1")
}

/// Owns an acquired OS lock, never the durable fence. On Unix closing one
/// copy does not release flock while another thread's fork still holds the
/// same open file description. Explicit unlock also covers early error exits.
pub struct ResourceLock(std::fs::File);
impl Drop for ResourceLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub struct Lease {
    metered: Option<Instant>,
    directory: Domain,
    _lock: ResourceLock,
    fence: Fence,
}

impl Lease {
    /// Shares exactly the same lock and durable generation record as CLI callers.
    pub fn take(path: &Path, workload: Workload) -> io::Result<Self> {
        Self::take_inner(path, workload, None, false)
    }

    pub fn take_provider(path: &Path, workload: Workload) -> io::Result<Self> {
        if !provider_owner(workload) {
            return Err(io::Error::other("invalid provider ownership type"));
        }
        Self::take_inner(path, workload, None, true)
    }

    pub fn take_reconciled(
        path: &Path,
        workload: Workload,
        previous: RetainedExecution,
    ) -> io::Result<Self> {
        if !provider_owner(workload) {
            return Err(io::Error::other("invalid provider ownership type"));
        }
        Self::take_inner(path, workload, Some(previous), true)
    }

    fn take_inner(
        path: &Path,
        workload: Workload,
        reconciled: Option<RetainedExecution>,
        provider: bool,
    ) -> io::Result<Self> {
        let directory = Domain::open(Directory::open(path).map_err(io::Error::other)?)?;
        let lock = directory
            .lock_file(".resource-lock")
            .map_err(io::Error::other)?;
        if let Err(error) = lock.try_lock() {
            if observing() {
                let phase = if matches!(error, TryLockError::WouldBlock) {
                    "busy_snapshot"
                } else {
                    "lock_error"
                };
                eprintln!(
                    "{}",
                    fence_event(phase, Some(workload), load(&directory).ok().as_ref())
                );
            }
            return Err(match error {
                TryLockError::WouldBlock => {
                    io::Error::new(io::ErrorKind::WouldBlock, "RESOURCE_BUSY")
                }
                TryLockError::Error(error) => error,
            });
        }
        let lock = ResourceLock(lock);
        let mut fence = load(&directory)?;
        directory.verify_source(&fence)?;
        recovery::resume(&directory, &mut fence)?;
        if let Some(previous) = reconciled {
            if retained(&fence) != Some(previous) {
                return Err(io::Error::other("RESOURCE_QUIESCENCE_UNCONFIRMED"));
            }
            budget::settle(&directory, previous.generation, None)?;
            fence.recovered_generation = Some(previous.generation);
        } else {
            reconcile_local_transfer(&mut fence).inspect_err(|_| {
                if observing() {
                    eprintln!(
                        "{}",
                        fence_event("reconciliation_failed", Some(workload), Some(&fence))
                    );
                }
            })?;
        }
        budget::check_free(&directory, fence.generation)?;
        fence.generation = fence
            .generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("ownership generation exhausted"))?;
        fence.profile = Some(directory.id);
        fence.owner = Some(workload);
        // This in-process lane does not launch a child. The CLI ownership
        // bridge intentionally never writes a recoverable local process.
        fence.local_transfer_pid = (workload == Workload::ModelTransfer).then(std::process::id);
        fence.provider_execution = None;
        fence.provider_dispatch = provider.then_some(DispatchEvidence::NotDispatched);
        fence.worker_lanes = None;
        write(&directory, &fence)?;
        Ok(Self {
            directory,
            _lock: lock,
            metered: None,
            fence,
        })
    }

    /// A supervised transfer can own descendants. The in-process PID alone
    /// must never make this fence recoverable if the controller disappears.
    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    pub(crate) fn require_transfer_drain(&mut self) -> io::Result<()> {
        if self.fence.owner != Some(Workload::ModelTransfer) {
            return Err(io::Error::other("expected a model transfer lease"));
        }
        self.fence.local_transfer_pid = None;
        write(&self.directory, &self.fence)
    }

    #[cfg(all(windows, feature = "memory-transfer-lab"))]
    pub(crate) fn fence_generation(&self) -> u64 {
        self.fence.generation
    }

    pub(crate) fn start_meter(&mut self) -> io::Result<()> {
        budget::begin(&self.directory, self.fence.generation)?;
        self.metered = Some(Instant::now());
        Ok(())
    }

    pub fn quiesced(mut self) -> io::Result<()> {
        if let Some(start) = self.metered {
            budget::settle(
                &self.directory,
                self.fence.generation,
                Some(start.elapsed().as_millis() as u64),
            )?;
        }
        self.fence.owner = None;
        self.fence.local_transfer_pid = None;
        self.fence.provider_execution = None;
        self.fence.provider_dispatch = None;
        write(&self.directory, &self.fence)
    }

    pub fn record_dispatch(&mut self, proof: DispatchEvidence) -> io::Result<()> {
        use DispatchEvidence::*;
        let previous = self.fence.provider_dispatch;
        if previous == Some(proof) {
            return Ok(());
        }
        let valid = match (previous, proof) {
            (Some(NotDispatched | Terminal), Intent(_))
            | (Some(Terminal), NotDispatched)
            | (Some(Intent(_) | Accepted(_) | Observed(_)), Terminal) => true,
            (Some(Intent(old)), Accepted(new) | Observed(new))
            | (Some(Accepted(old)), Observed(new))
            | (
                Some(Intent(old) | Accepted(old)),
                CancellationPending {
                    intent: new,
                    observed: false,
                },
            )
            | (
                Some(Observed(old)),
                CancellationPending {
                    intent: new,
                    observed: true,
                },
            ) => old == new,
            _ => false,
        };
        if !valid {
            return Err(io::Error::other("invalid provider execution transition"));
        }
        write(
            &self.directory,
            &Fence {
                provider_dispatch: Some(proof),
                recovery: self.fence.recovery.clone(),
                ..self.fence
            },
        )?;
        self.fence.provider_dispatch = Some(proof);
        Ok(())
    }

    pub fn mark_interrupted(&mut self) -> io::Result<Recovery> {
        match self.fence.provider_dispatch {
            Some(DispatchEvidence::Intent(intent) | DispatchEvidence::Accepted(intent)) => self
                .record_dispatch(DispatchEvidence::CancellationPending {
                    intent,
                    observed: false,
                })?,
            Some(DispatchEvidence::Observed(intent)) => {
                self.record_dispatch(DispatchEvidence::CancellationPending {
                    intent,
                    observed: true,
                })?
            }
            _ => (),
        }
        Ok(retained(&self.fence).map_or(Recovery::Unknown, RetainedExecution::recovery))
    }
}

pub fn retained_execution(path: &Path) -> io::Result<Option<RetainedExecution>> {
    let directory = Domain::open(Directory::open(path).map_err(io::Error::other)?)?;
    let record = load(&directory)?;
    directory.verify_source(&record)?;
    Ok(retained(&record))
}

/// A single enrolled Worker may share the profile fence between Evaluation
/// and bounded CPU Data. Every other caller uses the same exclusive OS lock.
pub struct WorkerOwnership {
    path: PathBuf,
    active: Mutex<Option<WorkerOwner>>,
    source: Option<String>,
}

struct WorkerOwner {
    lease: Lease,
    lanes: WorkerLanes,
    unconfirmed: bool,
}

pub struct WorkerPermit {
    owner: Arc<WorkerOwnership>,
    workload: Workload,
    generation: u64,
    finished: bool,
}

fn resource_busy() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "RESOURCE_BUSY")
}

impl WorkerOwnership {
    #[cfg(test)]
    pub fn new(path: PathBuf) -> Arc<Self> {
        Self::with_source(path, None)
    }

    pub fn with_source(path: PathBuf, source: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            path,
            active: Mutex::new(None),
            source,
        })
    }

    pub fn take(self: &Arc<Self>, workload: Workload) -> io::Result<WorkerPermit> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| io::Error::other("Worker ownership lock poisoned"))?;
        let generation = if let Some(owner) = active.as_mut() {
            let compatible = matches!(
                (workload, owner.lanes.compute, owner.lanes.transfer),
                (Workload::Evaluation | Workload::RuntimeProbe, None, Some(_))
                    | (
                        Workload::ModelTransfer,
                        Some((Workload::Evaluation | Workload::RuntimeProbe, _)),
                        None
                    )
            );

            if owner.unconfirmed || !compatible {
                return Err(resource_busy());
            }
            let generation = owner
                .lease
                .fence
                .generation
                .checked_add(1)
                .ok_or_else(|| io::Error::other("ownership generation exhausted"))?;
            let mut lanes = owner.lanes;
            lanes.assign(workload, generation);
            owner.reserve(lanes, generation, self.source.as_deref())?;
            generation
        } else {
            let lease = Lease::take(&self.path, workload)?;
            let generation = lease.fence.generation;
            let mut owner = WorkerOwner {
                lease,
                lanes: WorkerLanes {
                    version: 1,
                    ..WorkerLanes::default()
                },
                unconfirmed: false,
            };
            let mut lanes = owner.lanes;
            lanes.assign(workload, generation);
            owner.reserve(lanes, generation, self.source.as_deref())?;
            *active = Some(owner);
            generation
        };
        Ok(WorkerPermit {
            owner: self.clone(),
            workload,
            generation,
            finished: false,
        })
    }
}

impl WorkerLanes {
    fn assign(&mut self, workload: Workload, generation: u64) {
        if workload == Workload::ModelTransfer {
            self.transfer = Some(generation);
        } else {
            self.compute = Some((workload, generation));
        }
    }
}

impl WorkerOwner {
    fn reserve(
        &mut self,
        lanes: WorkerLanes,
        generation: u64,
        source: Option<&str>,
    ) -> io::Result<()> {
        if let Some(source) = source
            && let Some((workload, g)) = lanes.compute
            && g == generation
            && matches!(workload, Workload::Training | Workload::Evaluation)
        {
            self.lease.fence.recovery = Some(recovery::Operation::reserve(
                &self.lease.directory,
                source,
                g,
                workload,
            )?);
        }
        if let Err(err) = self.publish(lanes, generation) {
            self.unconfirmed = true;
            return Err(err);
        }
        Ok(())
    }
    fn publish(&mut self, lanes: WorkerLanes, generation: u64) -> io::Result<()> {
        let owner = lanes
            .compute
            .map(|(workload, _)| workload)
            .or_else(|| lanes.transfer.map(|_| Workload::ModelTransfer));
        let record = Fence {
            owner,
            generation,
            local_transfer_pid: (owner == Some(Workload::ModelTransfer)).then(std::process::id),
            worker_lanes: owner.map(|_| lanes),
            recovery: self
                .lease
                .fence
                .recovery
                .clone()
                .filter(|op| lanes.compute == Some((op.workload, op.generation))),
            ..self.lease.fence
        };
        write(&self.lease.directory, &record)?;
        self.lease.fence = record;
        self.lanes = lanes;
        Ok(())
    }
}

#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
impl WorkerPermit {
    /// Recover only a training reservation we still hold, before the dispatch transition.
    /// A failed transition to Dispatching must never enter this path.
    pub(crate) fn cancel_unstarted(mut self) -> io::Result<()> {
        let mut active = self.owner.active.lock().map_err(|_| resource_busy())?;
        let worker = active.as_mut().ok_or_else(resource_busy)?;
        if worker.unconfirmed
            || self.workload != Workload::Training
            || worker.lanes.transfer.is_some()
            || worker.lanes.compute != Some((self.workload, self.generation))
        {
            return Err(resource_busy());
        }
        let lease = &mut worker.lease;
        let mut saved = load(&lease.directory)?;
        lease.directory.verify_source(&saved)?;
        let operation = saved.recovery.as_ref().ok_or_else(resource_busy)?;
        if saved.generation != self.generation
            || operation.phase != recovery::Phase::Reserved
            || operation.generation != self.generation
            || !lease.fence.recovery.as_ref().is_some_and(|op| {
                op.operation == operation.operation && op.phase == recovery::Phase::Reserved
            })
        {
            return Err(resource_busy());
        }
        recovery::resume(&lease.directory, &mut saved)?;
        lease.fence = saved;
        self.finished = true;
        *active = None;
        Ok(())
    }
}

#[cfg(all(
    feature = "memory-transfer-lab",
    any(windows, all(target_os = "macos", target_arch = "aarch64"))
))]
pub(crate) fn memory_idle_observation<T>(
    authority: &Directory,
    observe: impl FnOnce(u64) -> io::Result<T>,
) -> io::Result<Option<T>> {
    let lock = authority
        .lock_file(".resource-lock")
        .map_err(io::Error::other)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let _lock = ResourceLock(lock);
    let fence = load(authority)?;
    if fence.owner.is_some() || fence.recovery.is_some() {
        return Ok(None);
    }
    budget::check_free(authority, fence.generation)?;
    observe(fence.generation).map(Some)
}

#[cfg(all(windows, feature = "memory-transfer-lab"))]
impl WorkerPermit {
    pub(crate) fn memory_score_authority(&self) -> io::Result<(Directory, u64)> {
        let active = self.owner.active.lock().map_err(|_| resource_busy())?;
        let owner = active.as_ref().ok_or_else(resource_busy)?;
        if self.finished
            || owner.unconfirmed
            || self.workload != Workload::Evaluation
            || owner.lanes.compute != Some((Workload::Evaluation, self.generation))
        {
            return Err(resource_busy());
        }
        let directory = owner
            .lease
            .directory
            .try_clone()
            .map_err(io::Error::other)?;
        Ok((directory, self.generation))
    }
}

impl kvalah_worker::ExecutionPermit for WorkerPermit {
    fn before_dispatch(&mut self) -> io::Result<()> {
        let mut active = self.owner.active.lock().map_err(|_| resource_busy())?;
        let owner = active.as_mut().ok_or_else(resource_busy)?;
        if self.workload == Workload::ModelTransfer && owner.lanes.transfer == Some(self.generation)
        {
            return Ok(());
        }
        if owner.lanes.compute != Some((self.workload, self.generation)) {
            return Err(resource_busy());
        }
        if owner.lease.fence.recovery.is_some() {
            recovery::dispatch(
                &owner.lease.directory,
                &mut owner.lease.fence,
                self.generation,
            )?;
        }
        Ok(())
    }
    fn quiesced(mut self: Box<Self>) -> io::Result<()> {
        {
            let mut active = self
                .owner
                .active
                .lock()
                .map_err(|_| io::Error::other("Worker ownership lock poisoned"))?;
            let owner = active.as_mut().ok_or_else(resource_busy)?;
            let mut lanes = owner.lanes;
            if self.workload == Workload::ModelTransfer && lanes.transfer == Some(self.generation) {
                lanes.transfer = None;
            } else if lanes.compute == Some((self.workload, self.generation)) {
                if owner.lease.fence.recovery.is_some() {
                    recovery::complete(
                        &owner.lease.directory,
                        &mut owner.lease.fence,
                        self.generation,
                    )?;
                }
                lanes.compute = None;
            } else {
                return Err(io::Error::other("ownership generation changed"));
            }
            owner.publish(lanes, owner.lease.fence.generation)?;
            if lanes.compute.is_none() && lanes.transfer.is_none() {
                *active = None;
            }
        }
        self.finished = true;
        Ok(())
    }
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        if !self.finished
            && let Ok(mut active) = self.owner.active.lock()
            && let Some(owner) = active.as_mut()
        {
            owner.unconfirmed = true;
        }
    }
}

fn provider_owner(workload: Workload) -> bool {
    matches!(
        workload,
        Workload::Inference
            | Workload::AgentTask
            | Workload::Hybrid
            | Workload::DistributedInference
    )
}

fn retained(fence: &Fence) -> Option<RetainedExecution> {
    let owner = fence.owner?;
    if !provider_owner(owner) {
        return None;
    }
    Some(RetainedExecution {
        generation: fence.generation,
        owner,
        proof: if let Some(dispatch) = fence.provider_dispatch {
            RetainedProof::Dispatch(dispatch)
        } else {
            RetainedProof::Legacy(fence.provider_execution?)
        },
    })
}

/// A revoked MT01 session ran the transfer in this process, without children.
/// Recover only this profile and generation after an exclusive OS exit proof.
#[cfg(all(
    feature = "memory-transfer-lab",
    any(windows, all(target_os = "macos", target_arch = "aarch64"))
))]
pub(crate) fn reconcile_cache(profile: Directory, expected: u64) -> io::Result<()> {
    let dir = Domain::open(profile)?;
    let lock = dir.lock_file(".resource-lock").map_err(io::Error::other)?;
    lock.try_lock().map_err(|_| resource_busy())?;
    let _lock = ResourceLock(lock);
    let mut fence = load(&dir)?;
    dir.verify_source(&fence)?;
    if expected == 0
        || fence.generation != expected
        || fence.owner != Some(Workload::ModelTransfer)
        || fence.profile != Some(dir.id)
        || fence.worker_lanes.is_some()
        || fence.recovery.is_some()
        || fence.provider_dispatch.is_some()
        || fence.provider_execution.is_some()
    {
        return Err(io::Error::other("ambiguous transfer owner"));
    }
    reconcile_local_transfer(&mut fence)?;
    budget::settle_cache(&dir, expected)?;
    // No enrollment or new execution. Retain the accounting generation.
    fence.owner = None;
    fence.local_transfer_pid = None;
    write(&dir, &fence)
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

pub fn lock_quiescent(profile: &Directory) -> io::Result<ResourceLock> {
    let dir = Domain::open(profile.try_clone().map_err(io::Error::other)?)?;
    let lock = dir.lock_file(".resource-lock").map_err(io::Error::other)?;
    lock.try_lock().map_err(|_| resource_busy())?;
    let lock = ResourceLock(lock);
    let fence = load(&dir)?;
    if fence.owner.is_some()
        || fence
            .worker_lanes
            .is_some_and(|lanes| lanes.compute.is_some() || lanes.transfer.is_some())
    {
        return Err(io::Error::other("RESOURCE_QUIESCENCE_UNCONFIRMED"));
    }
    Ok(lock)
}

fn load(dir: &Directory) -> io::Result<Fence> {
    match dir
        .read("resource-ownership.json", 4096)
        .map_err(io::Error::other)?
    {
        None => Err(io::Error::other("authority fence missing")),
        Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
    }
}

fn write(dir: &Domain, fence: &Fence) -> io::Result<()> {
    let bytes = serde_json::to_vec(fence)?;
    dir.replace("resource-ownership.json", &bytes)
        .map_err(io::Error::other)?;
    dir.mirror("resource-ownership.json", &bytes)?;
    if observing() {
        let phase = if fence.owner.is_none() {
            "quiescent_persisted"
        } else {
            "fence_persisted"
        };
        eprintln!("{}", fence_event(phase, None, Some(fence)));
    }
    Ok(())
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
    let dir = Domain::open(Directory::open(path).map_err(io::Error::other)?)?;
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
    let _lock = ResourceLock(lock);
    let mut fence = load(&dir)?;
    if dir.verify_source(&fence).is_err()
        || recovery::resume(&dir, &mut fence).is_err()
        || reconcile_local_transfer(&mut fence).is_err()
    {
        send(json!({"error":"RESOURCE_QUIESCENCE_UNCONFIRMED","generation":fence.generation}))?;
        return Ok(());
    }
    budget::check_free(&dir, fence.generation)?;
    fence.generation = fence
        .generation
        .checked_add(1)
        .ok_or_else(|| io::Error::other("ownership generation exhausted"))?;
    let generation = fence.generation;
    // Persist a consumed offer before the first byte reaches the peer.
    // This lock alone authorizes acceptance. EOF cannot resubmit the offer.
    fence = Fence {
        generation,
        profile: Some(dir.id),
        recovered_generation: fence.recovered_generation,
        ..Fence::default()
    };
    write(&dir, &fence)?;
    let mut input = io::stdin().lock();
    send(json!({"state":"offered","generation":generation}))?;
    if command(&mut input)? != json!({"op":"accept","generation":generation}) {
        return Err(io::Error::other("invalid ownership acceptance"));
    }
    fence.owner = Some(workload);
    fence.local_transfer_pid = None;
    fence.provider_execution = None;
    fence.provider_dispatch = None;
    fence.worker_lanes = None;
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
    #[cfg(all(
        feature = "memory-transfer-lab",
        any(windows, all(target_os = "macos", target_arch = "aarch64"))
    ))]
    #[test]
    fn cache_owner_requires_exact_exit_and_charges_once() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let open = || Directory::open(temp.path()).unwrap();
        let mut lease = Lease::take(temp.path(), Workload::ModelTransfer).unwrap();
        let g = lease.fence.generation;
        lease.start_meter().unwrap();
        assert!(reconcile_cache(open(), g).is_err());
        let domain = Domain::open(open()).unwrap();
        drop(lease);
        assert!(reconcile_cache(open(), g).is_err()); // owner PID still exists
        let mut f = load(&domain).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        f.local_transfer_pid = Some(child.id());
        write(&domain, &f).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(reconcile_cache(open(), g + 1).is_err());
        assert!(budget::check_free(&domain, g).is_err());
        reconcile_cache(open(), g).unwrap();
        let read = || -> Value {
            serde_json::from_slice(
                &open()
                    .read("compute-budget-v1.json", 65536)
                    .unwrap()
                    .unwrap(),
            )
            .unwrap()
        };
        let after = read();
        assert!(
            after["pending"].is_null()
                && after["settled"] == g
                && after["provider_ms"].as_u64().unwrap() > 0
        );
        assert!(reconcile_cache(open(), g).is_err());
        assert_eq!(after, read());
        let saved = load(&domain).unwrap();
        assert_eq!(saved.recovered_generation, Some(g));
        assert!(saved.owner.is_none());
        Lease::take(temp.path(), Workload::ModelTransfer)
            .unwrap()
            .quiesced()
            .unwrap();
    }

    #[test]
    fn refused_training_never_settles_an_unknown_dispatch() {
        use kvalah_worker::ExecutionPermit as _;
        let tmp = kvalah_platform::private_tempdir().unwrap();
        let path = tmp.path();
        let worker = WorkerOwnership::with_source(path.into(), Some("desktop".into()));
        let profile = Directory::open(path).unwrap();
        let permit = worker.take(Workload::Training).unwrap();
        assert!(lock_quiescent(&profile).is_err());
        let g = permit.generation;
        permit.cancel_unstarted().unwrap();
        let host = Domain::open(Directory::open(path).unwrap()).unwrap();
        let saved = load(&host).unwrap();
        assert_eq!(saved.recovered_generation, Some(g));
        assert!(saved.owner.is_none() && saved.recovery.is_none());
        let receipt = || host.read("compute-budget-v1.json", 65536).unwrap().unwrap();
        let first = receipt();
        assert_eq!(
            serde_json::from_slice::<Value>(&first).unwrap()["worker_receipt"][0],
            g
        );
        drop(lock_quiescent(&profile).unwrap());
        let mut next = worker.take(Workload::Training).unwrap();
        next.before_dispatch().unwrap();
        assert!(next.cancel_unstarted().is_err());
        drop(worker);
        assert!(lock_quiescent(&profile).is_err());
        assert!(Lease::take(path, Workload::Training).is_err());
        assert_eq!(receipt(), first);
    }

    #[test]
    fn worker_lanes_publish_and_release_independent_owners_under_the_original_lock() {
        use kvalah_worker::ExecutionPermit as _;

        let dir = kvalah_platform::private_tempdir().unwrap();
        let authority = WorkerOwnership::new(dir.path().into());
        let contender = WorkerOwnership::new(dir.path().into());
        let directory = Directory::open(dir.path()).unwrap();

        for (first, second) in [
            (Workload::ModelTransfer, Workload::Evaluation),
            (Workload::Evaluation, Workload::ModelTransfer),
            (Workload::RuntimeProbe, Workload::ModelTransfer),
            (Workload::ModelTransfer, Workload::RuntimeProbe),
        ] {
            let a = Box::new(authority.take(first).unwrap());
            let b = Box::new(authority.take(second).unwrap());
            assert_ne!(a.generation, b.generation);
            let live = load(&directory).unwrap().worker_lanes.unwrap();
            assert!(live.compute.is_some() && live.transfer.is_some());
            assert!(contender.take(Workload::ModelTransfer).is_err());
            assert!(authority.take(Workload::ModelTransfer).is_err());
            assert!(authority.take(Workload::ModelLoading).is_err());
            assert!(authority.take(Workload::RuntimeProbe).is_err());
            assert!(Lease::take(dir.path(), Workload::AgentTask).is_err());
            b.quiesced().unwrap();
            assert_eq!(load(&directory).unwrap().owner, Some(first));
            a.quiesced().unwrap();
            assert!(load(&directory).unwrap().owner.is_none());
        }

        let compute = authority.take(Workload::Evaluation).unwrap();
        let transfer = Box::new(authority.take(Workload::ModelTransfer).unwrap());
        drop(compute);
        transfer.quiesced().unwrap();
        assert!(authority.take(Workload::ModelTransfer).is_err());
        drop(authority);
        assert!(contender.take(Workload::ModelTransfer).is_err());
        assert_eq!(load(&directory).unwrap().owner, Some(Workload::Evaluation));
    }

    #[test]
    fn duplicate_handle_does_not_extend_a_released_resource_lock() {
        let dir = kvalah_platform::private_tempdir().unwrap();
        let first = Lease::take(dir.path(), Workload::Training).unwrap();
        let duplicate = first._lock.0.try_clone().unwrap();
        assert_eq!(
            Lease::take(dir.path(), Workload::Evaluation)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        first.quiesced().unwrap();
        let next = Lease::take(dir.path(), Workload::Evaluation).unwrap();
        assert_eq!(next.fence.generation, 2);
        drop(duplicate);
        assert!(Lease::take(dir.path(), Workload::Training).is_err());
        let inherited = next._lock.0.try_clone().unwrap();
        drop(next);
        let error = Lease::take(dir.path(), Workload::Training).err().unwrap();
        assert_eq!(error.to_string(), "RESOURCE_QUIESCENCE_UNCONFIRMED");
        drop(inherited);
    }

    #[test]
    fn a_retained_execution_can_only_recover_its_own_generation() {
        let dir = kvalah_platform::private_tempdir().unwrap();
        let proof: LocalExecution = serde_json::from_value(json!({
            "address":"127.0.0.1:1234","kind":"openai","pid":42,"created":10
        }))
        .unwrap();
        let request = [1_u8; 16];
        let intent = serde_json::from_value(json!({"request":request,"instance":proof})).unwrap();
        let mut first = Lease::take_provider(dir.path(), Workload::Inference).unwrap();
        first
            .record_dispatch(DispatchEvidence::Intent(intent))
            .unwrap();
        drop(first);
        let retained = retained_execution(dir.path()).unwrap().unwrap();
        assert!(Lease::take(dir.path(), Workload::AgentTask).is_err());
        let mut second = Lease::take_reconciled(dir.path(), Workload::AgentTask, retained).unwrap();
        assert_eq!(second.fence.recovered_generation, Some(1));
        assert_eq!(
            second.fence.provider_dispatch,
            Some(DispatchEvidence::NotDispatched)
        );
        assert!(
            second
                .record_dispatch(DispatchEvidence::Observed(intent))
                .is_err()
        );
        second
            .record_dispatch(DispatchEvidence::Intent(intent))
            .unwrap();
        second
            .record_dispatch(DispatchEvidence::Observed(intent))
            .unwrap();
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

#[cfg(test)]
#[test]
fn evaluation_contention_keeps_the_live_generation_and_distinguishes_retention() {
    let dir = tempfile::tempdir().unwrap();
    let owner = Lease::take(dir.path(), Workload::RuntimeProbe).unwrap();
    let first = owner.fence.generation;
    let conflict = Lease::take(dir.path(), Workload::Evaluation).err().unwrap();
    assert_eq!(conflict.kind(), io::ErrorKind::WouldBlock);
    let observed = load(&owner.directory).unwrap();
    let event = fence_event("busy_snapshot", Some(Workload::Evaluation), Some(&observed));
    assert_eq!(event["owner"], json!(Workload::RuntimeProbe));
    assert_eq!(event["generation"], first);
    assert_eq!(event["providerTerminal"], Value::Null);
    assert!(!event.to_string().contains("pid"));
    owner.quiesced().unwrap();
    let second = Lease::take(dir.path(), Workload::Evaluation).unwrap();
    assert!(second.fence.generation > first);
    drop(second);
    let denied = Lease::take(dir.path(), Workload::Evaluation).err().unwrap();
    assert_eq!(denied.to_string(), "RESOURCE_QUIESCENCE_UNCONFIRMED");
}
