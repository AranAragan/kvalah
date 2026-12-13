use super::{App, offload};
use kvalah_offload::{
    Control, Error, Request,
    delegation::{Failure, Result, Task},
    queue::{
        Lane, Limits, Priority, Queue, QueueEvent, StopReason, Submission, Subscriber, WorkId,
        WorkKey,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Notify, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

const EXECUTION_LIMIT: Duration = Duration::from_secs(120);

// Index by Tokio task id outside the work future. Even unwinding jobs
// can then be attributed without trusting a damaged return value.
struct Watcher(tokio::task::JoinHandle<()>);
impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn outcome<T>(
    owners: &mut HashMap<tokio::task::Id, (T, Lane)>,
    joined: std::result::Result<(tokio::task::Id, Result<Value>), tokio::task::JoinError>,
) -> std::io::Result<(T, Result<Value>)> {
    let key = match &joined {
        Ok((id, _)) => *id,
        Err(e) => e.id(),
    };
    let (id, lane) = owners
        .remove(&key)
        .ok_or_else(|| std::io::Error::other("lost Offload task owner"))?;
    let value = match joined {
        Ok((_, result)) => result,
        Err(_) if lane == Lane::Cpu => Err(Error::ReadFailed.into()),
        Err(_) => Err(Failure::QuiescenceUnconfirmed),
    };
    Ok((id, value))
}

#[tokio::test]
async fn isolated_panic_preserves_other_jobs_and_fences_unknown_model() {
    let mut jobs = JoinSet::new();
    let mut owners = HashMap::new();
    for (id, lane) in [(1, Lane::Cpu), (2, Lane::Model), (3, Lane::Cpu)] {
        let handle = jobs.spawn(async move {
            assert_eq!(id, 3, "isolated lab panic");
            Ok(json!(3))
        });
        owners.insert(handle.id(), (id, lane));
    }
    let mut observed = HashMap::new();
    while let Some(joined) = jobs.join_next_with_id().await {
        let (id, value) = outcome(&mut owners, joined).unwrap();
        observed.insert(id, value);
    }
    assert!(owners.is_empty());
    assert_eq!(observed[&1], Err(Error::ReadFailed.into()));
    assert_eq!(observed[&2], Err(Failure::QuiescenceUnconfirmed));
    assert_eq!(observed[&3], Ok(json!(3)));
}

pub(super) enum Work {
    Compute(Request),
    Intelligence(kvalah_offload::panel::Query),
    Delegate {
        input: Task,
        settings: Value,
    },
    Reserve {
        ttl: Duration,
        release: CancellationToken,
        issued: oneshot::Sender<()>,
    },
}

impl Work {
    pub(super) fn model(app: &App, input: Value) -> Result<(Self, Option<WorkKey>)> {
        let task = Task::parse(input.clone())?;
        let offload = app.offload.as_ref().ok_or(Failure::ModelUnavailable)?;
        offload.workspace.check_delegation_input(&task)?;
        let settings = offload::settings_snapshot(app)?;
        let key = if task.inline_only() {
            // Source documents can change between submissions. Only immutable
            // inline input with the same admitted namespace and settings may join.
            let bytes =
                serde_json::to_vec(&(&input, &settings)).map_err(|_| Failure::InvalidTask)?;
            Some(WorkKey {
                authority: Sha256::digest(offload.binding.as_bytes()).into(),
                input: Sha256::digest(bytes).into(),
            })
        } else {
            None
        };
        Ok((
            Self::Delegate {
                input: task,
                settings,
            },
            key,
        ))
    }

    fn lane(&self) -> Lane {
        match self {
            Self::Compute(_) | Self::Intelligence(_) => Lane::Cpu,
            Self::Delegate { input, .. } if input.deterministic() => Lane::Cpu,
            Self::Delegate { .. } | Self::Reserve { .. } => Lane::Model,
        }
    }

    async fn run(self, app: Arc<App>, stop: CancellationToken) -> Result<Value> {
        let control = match self.lane() {
            Lane::Cpu => Control::new(Duration::from_millis(kvalah_offload::DEFAULT_TIMEOUT_MS)),
            Lane::Model => Control::for_delegation(EXECUTION_LIMIT),
        };
        let cancellation = {
            let control = control.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                stop.cancelled().await;
                control.cancel();
            })
        };
        let _watcher = Watcher(cancellation);
        self.execute(app, control, stop).await
    }

    async fn execute(
        self,
        app: Arc<App>,
        control: Control,
        stop: CancellationToken,
    ) -> Result<Value> {
        let offload = app
            .offload
            .as_ref()
            .ok_or(Failure::ModelUnavailable)?
            .clone();
        match self {
            Self::Intelligence(query) => {
                tokio::task::spawn_blocking(move || query.execute(&offload.workspace, &control))
                    .await
                    .map_err(|_| Error::ReadFailed)?
                    .map_err(Failure::from)
            }
            Self::Compute(request) => {
                tokio::task::spawn_blocking(move || offload.workspace.execute(request, &control))
                    .await
                    .map_err(|_| Error::ReadFailed)?
                    .map_err(Failure::from)
            }
            Self::Reserve {
                ttl,
                release,
                issued,
            } => {
                let lease = offload::reserve(app, stop.clone()).await?;
                let reason = if issued.send(()).is_err() {
                    "disconnected"
                } else {
                    tokio::select! {
                        biased;
                        () = stop.cancelled() => "cancelled",
                        () = release.cancelled() => "released",
                        () = tokio::time::sleep(ttl) => "expired",
                    }
                };
                lease
                    .quiesced()
                    .map_err(|_| Failure::QuiescenceUnconfirmed)?;
                Ok(json!({"end":reason}))
            }
            Self::Delegate { input, settings } => {
                offload::run_task(app, offload, input, settings, &control, stop).await
            }
        }
    }
}

struct Pending {
    submitted: Instant,
    job: WorkId,
    lane: Lane,
    result: oneshot::Sender<Result<Value>>,
}

struct State {
    queue: Queue<Work>,
    pending: HashMap<Subscriber, Pending>,
    running: HashMap<WorkId, CancellationToken>,
    retained_model: Option<WorkId>,
    recheck: bool,
    submissions: u64,
    completed: u64,
    deduplicated: u64,
    cancelled: u64,
    queue_timeouts: u64,
    execution_timeouts: u64,
}

impl State {
    fn events(&mut self, events: Vec<QueueEvent>) {
        for event in events {
            match event {
                QueueEvent::Stopped(id, reason) => {
                    let result = match reason {
                        StopReason::Cancelled | StopReason::Shutdown => {
                            self.cancelled += 1;
                            Failure::from(Error::Cancelled)
                        }
                        StopReason::QueueTimeout => {
                            self.queue_timeouts += 1;
                            Failure::from(Error::Deadline)
                        }
                        StopReason::ExecutionTimeout => {
                            self.execution_timeouts += 1;
                            Failure::from(Error::Deadline)
                        }
                        StopReason::Deadline => Failure::from(Error::Deadline),
                    };
                    if let Some(pending) = self.pending.remove(&id) {
                        let _ = pending.result.send(Err(result));
                    }
                }
                QueueEvent::StopBackend(job) => {
                    if let Some(runtime) = self.running.get(&job) {
                        runtime.cancel();
                    }
                }
            }
        }
    }

    fn cancel(&mut self, subscriber: Subscriber) {
        let events = self.queue.cancel(subscriber);
        self.events(events);
    }

    fn finish(&mut self, id: WorkId, result: Result<Value>) {
        self.running.remove(&id);
        if result == Err(Failure::QuiescenceUnconfirmed) {
            // No terminal proof. Keep the model lane fenced for this instance.
            // A restart reuses the Desktop's durable authority reconciliation.
            self.retained_model = Some(id);
            self.recheck = true;
            let pending: Vec<_> = self
                .pending
                .iter()
                .filter_map(|(key, request)| (request.lane == Lane::Model).then_some(*key))
                .collect();
            for subscriber in pending {
                if let Some(entry) = self.pending.remove(&subscriber) {
                    let _ = entry.result.send(Err(Failure::QuiescenceUnconfirmed));
                }
                self.cancel(subscriber);
            }
            return;
        }
        self.completed += 1;
        let (subscribers, events) = self.queue.finish_verified(id, Instant::now());
        self.events(events);
        for subscriber in subscribers {
            if let Some(entry) = self.pending.remove(&subscriber) {
                let _ = entry.result.send(result.clone());
            }
        }
    }
}

pub(super) struct Executor {
    state: Mutex<State>,
    wake: Notify,
}

impl Executor {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                queue: Queue::new(Limits::default()),
                pending: HashMap::new(),
                running: HashMap::new(),
                retained_model: None,
                recheck: false,
                submissions: 0,
                completed: 0,
                deduplicated: 0,
                cancelled: 0,
                queue_timeouts: 0,
                execution_timeouts: 0,
            }),
            wake: Notify::new(),
        }
    }

    pub(super) fn submit(
        self: &Arc<Self>,
        subscriber: Subscriber,
        input: Work,
        key: Option<WorkKey>,
        timeout: Duration,
        background: bool,
    ) -> Result<Ticket> {
        let mut state = self.state.lock().map_err(|_| Failure::ResourceDenied)?;
        let lane = input.lane();
        if lane == Lane::Model && state.retained_model.is_some() {
            state.recheck = true;
            self.wake.notify_one();
            return Err(Failure::QuiescenceUnconfirmed);
        }
        let now = Instant::now();
        let id = state
            .queue
            .submit(
                Submission {
                    subscriber,
                    lane,
                    priority: if background {
                        Priority::Background
                    } else {
                        Priority::Interactive
                    },
                    key,
                    deadline: now + timeout,
                    input,
                },
                now,
            )
            .map_err(|_| Failure::ResourceBusy)?;
        let (result, receiver) = oneshot::channel();
        state.submissions += 1;
        if state.pending.values().any(|pending| pending.job == id) {
            state.deduplicated += 1;
        }
        state.pending.insert(
            subscriber,
            Pending {
                submitted: now,
                job: id,
                lane,
                result,
            },
        );
        self.wake.notify_one();
        Ok(Ticket {
            executor: self.clone(),
            subscriber,
            receiver,
        })
    }

    pub(super) fn cancel(&self, subscriber: Subscriber) {
        if let Ok(mut state) = self.state.lock() {
            state.cancel(subscriber);
            self.wake.notify_one();
        }
    }

    pub(super) fn disconnect(&self, client: u64) {
        if let Ok(mut state) = self.state.lock() {
            let pending: Vec<_> = state
                .pending
                .keys()
                .filter(|sub| sub.client == client)
                .copied()
                .collect();
            for subscriber in pending {
                state.cancel(subscriber);
            }
            self.wake.notify_one();
        }
    }

    pub(super) fn metrics(&self) -> Result<Value> {
        let state = self.state.lock().map_err(|_| Failure::ResourceDenied)?;
        Ok(json!({
            "pendingSubscribers":state.pending.len(),
            "activeJobs":state.running.len(),
            "submissions":state.submissions,
            "completed":state.completed,
            "deduplicated":state.deduplicated,
            "cancelled":state.cancelled,
            "queueTimeouts":state.queue_timeouts,
            "executionTimeouts":state.execution_timeouts,
            "modelFenced":state.retained_model.is_some(),
        }))
    }

    pub(super) async fn run(&self, app: Arc<App>) -> std::io::Result<()> {
        let mut jobs = JoinSet::new();
        let mut owners = HashMap::new();
        let mut probes = JoinSet::new();
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        while !app.shutdown.is_cancelled() {
            {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| std::io::Error::other("Offload queue poisoned"))?;
                if let Some(id) = state.retained_model
                    && state.recheck
                    && probes.is_empty()
                {
                    state.recheck = false;
                    let app = app.clone();
                    probes.spawn(async move {
                        // At most one bounded retry per demand, outside the
                        // queue mutex. Never dispatch until ownership is durable.
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        offload::reconcile(app).await.then_some(id)
                    });
                }
                for lane in [Lane::Cpu, Lane::Model] {
                    let (work, events) = state.queue.dispatch(lane, Instant::now());
                    state.events(events);
                    if let Some(work) = work {
                        let stop = app.shutdown.child_token();
                        if std::env::var("KVALAH_OWNERSHIP_TRACE").as_deref() == Ok("1")
                            && let Some(start) = state
                                .pending
                                .values()
                                .filter(|p| p.job == work.id)
                                .map(|p| p.submitted)
                                .min()
                        {
                            offload::elapsed("oldest_pending_wait", start);
                        }
                        state.running.insert(work.id, stop.clone());
                        let app = app.clone();
                        let handle = jobs.spawn(work.input.run(app, stop));
                        owners.insert(handle.id(), (work.id, lane));
                    }
                }
            }
            tokio::select! {
                () = app.shutdown.cancelled() => break,
                () = self.wake.notified() => {},
                _ = tick.tick() => {},
                Some(probe)=probes.join_next(), if !probes.is_empty()=>{
                    if let Ok(Some(id))=probe{
                        let mut state=self.state.lock().map_err(|_|std::io::Error::other("Offload queue poisoned"))?;
                        if state.retained_model==Some(id){
                            state.retained_model=None;
                            state.recheck=false;
                            state.finish(id,Err(Failure::ModelInterrupted));
                        }
                    }
                }
                Some(joined) = jobs.join_next_with_id(), if !jobs.is_empty() => {
                    let (id,value)=outcome(&mut owners,joined)?;
                    let mut state=self.state.lock().map_err(|_|std::io::Error::other("Offload queue poisoned"))?;
                    if !state.running.contains_key(&id){return Err(std::io::Error::other("Offload authority mismatch"))}
                    state.finish(id,value);
                }
            }
        }
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| std::io::Error::other("Offload queue poisoned"))?;
            let events = state.queue.shutdown();
            state.events(events);
        }
        // Keep the profile alive until every in-process job has acknowledged
        // cancellation or established its durable execution fence.
        while jobs.join_next().await.is_some() {}
        Ok(())
    }
}

pub(super) struct Ticket {
    executor: Arc<Executor>,
    subscriber: Subscriber,
    receiver: oneshot::Receiver<Result<Value>>,
}

impl Ticket {
    pub(super) async fn result(mut self) -> Result<Value> {
        (&mut self.receiver)
            .await
            .map_err(|_| Failure::ResourceDenied)?
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.executor.cancel(self.subscriber);
    }
}
