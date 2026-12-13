//! Bounded in-process dispatch for an authenticated local service.
//! A dispatched job occupies its lane until the caller proves backend completion.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lane {
    Cpu,
    Model,
}

impl Lane {
    fn slot(self) -> usize {
        match self {
            Self::Cpu => 0,
            Self::Model => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Priority {
    Background,
    Interactive,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Subscriber {
    pub client: u64,
    pub request: u64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WorkId(u64);

/// Only the service may create this key after checking authority and that the
/// work is safe to share. Omit the key for a mutable source without a snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkKey {
    pub authority: [u8; 32],
    pub input: [u8; 32],
}

pub struct Submission<T> {
    pub subscriber: Subscriber,
    pub lane: Lane,
    pub priority: Priority,
    pub key: Option<WorkKey>,
    pub deadline: Instant,
    pub input: T,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rejection {
    Overloaded,
    DuplicateRequest,
    Deadline,
    Shutdown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    Cancelled,
    QueueTimeout,
    ExecutionTimeout,
    Deadline,
    Shutdown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueEvent {
    Stopped(Subscriber, StopReason),
    StopBackend(WorkId),
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub queued: usize,
    pub per_client: usize,
    pub subscribers_per_job: usize,
    pub aging: Duration,
    pub queue_timeout: Duration,
    pub execution_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            queued: 64,
            per_client: 16,
            subscribers_per_job: 16,
            aging: Duration::from_secs(30),
            queue_timeout: Duration::from_secs(60),
            execution_timeout: Duration::from_secs(120),
        }
    }
}

struct Subscription {
    id: Subscriber,
    priority: Priority,
    deadline: Instant,
}

struct Job {
    id: WorkId,
    lane: Lane,
    key: Option<WorkKey>,
    subscribers: Vec<Subscription>,
    until: Instant,
}

impl Job {
    fn owner(&self) -> u64 {
        self.subscribers[0].id.client
    }

    fn priority(&self) -> Priority {
        self.subscribers
            .iter()
            .map(|subscriber| subscriber.priority)
            .max()
            .unwrap_or(Priority::Background)
    }

    fn remove(
        &mut self,
        mut reason: impl FnMut(&Subscription) -> Option<StopReason>,
        events: &mut Vec<QueueEvent>,
    ) {
        self.subscribers.retain(|subscription| {
            if let Some(reason) = reason(subscription) {
                events.push(QueueEvent::Stopped(subscription.id, reason));
                false
            } else {
                true
            }
        });
    }
}

struct Waiting<T> {
    job: Job,
    input: T,
    since: Instant,
}

pub struct Dispatch<T> {
    pub id: WorkId,
    pub input: T,
}

pub struct Queue<T> {
    limits: Limits,
    waiting: VecDeque<Waiting<T>>,
    running: [Option<Job>; 2],
    last_owner: [Option<u64>; 2],
    next_id: u64,
    shutdown: bool,
}

impl<T> Queue<T> {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits: Limits {
                queued: limits.queued.clamp(1, 64),
                per_client: limits.per_client.clamp(1, 16),
                subscribers_per_job: limits.subscribers_per_job.clamp(1, 16),
                aging: limits.aging.min(Duration::from_secs(30)),
                queue_timeout: limits.queue_timeout.min(Duration::from_secs(120)),
                execution_timeout: limits.execution_timeout.min(Duration::from_secs(600)),
            },
            waiting: VecDeque::new(),
            running: [None, None],
            last_owner: [None, None],
            next_id: 1,
            shutdown: false,
        }
    }

    pub fn submit(
        &mut self,
        request: Submission<T>,
        now: Instant,
    ) -> std::result::Result<WorkId, Rejection> {
        if self.shutdown {
            return Err(Rejection::Shutdown);
        }
        if request.deadline <= now {
            return Err(Rejection::Deadline);
        }
        let mut client_count = 0;
        for subscription in self
            .waiting
            .iter()
            .map(|item| &item.job)
            .chain(self.running.iter().flatten())
            .flat_map(|job| &job.subscribers)
        {
            if subscription.id == request.subscriber {
                return Err(Rejection::DuplicateRequest);
            }
            if subscription.id.client == request.subscriber.client {
                client_count += 1;
            }
        }
        if client_count >= self.limits.per_client {
            return Err(Rejection::Overloaded);
        }
        let subscription = Subscription {
            id: request.subscriber,
            priority: request.priority,
            deadline: request.deadline,
        };
        let matches = |job: &&mut Job| {
            job.lane == request.lane
                && request.key.is_some()
                && job.key == request.key
                && job.until > now
                && job.subscribers.iter().any(|item| item.deadline > now)
        };
        if let Some(job) = self
            .waiting
            .iter_mut()
            .map(|item| &mut item.job)
            .chain(self.running.iter_mut().flatten())
            .find(matches)
        {
            if job.subscribers.len() >= self.limits.subscribers_per_job {
                return Err(Rejection::Overloaded);
            }
            job.subscribers.push(subscription);
            return Ok(job.id);
        }
        if self.waiting.len() >= self.limits.queued {
            return Err(Rejection::Overloaded);
        }
        let id = WorkId(self.next_id);
        self.next_id = self.next_id.checked_add(1).ok_or(Rejection::Overloaded)?;
        self.waiting.push_back(Waiting {
            job: Job {
                id,
                lane: request.lane,
                key: request.key,
                subscribers: vec![subscription],
                until: now + self.limits.queue_timeout,
            },
            input: request.input,
            since: now,
        });
        Ok(id)
    }

    /// Drive deadlines before dispatching. A draining backend is never reusable.
    pub fn dispatch(&mut self, lane: Lane, now: Instant) -> (Option<Dispatch<T>>, Vec<QueueEvent>) {
        let events = self.tick(now);
        let slot = lane.slot();
        if self.shutdown || self.running[slot].is_some() {
            return (None, events);
        }
        let candidates = self
            .waiting
            .iter()
            .enumerate()
            .filter(|(_, item)| item.job.lane == lane);
        let position = candidates
            .clone()
            .find(|(_, item)| now.duration_since(item.since) >= self.limits.aging)
            .or_else(|| {
                candidates.min_by_key(|(_, item)| {
                    let owner = item.job.owner();
                    (
                        std::cmp::Reverse(item.job.priority()),
                        self.last_owner[slot].is_some_and(|last| owner <= last),
                        owner,
                    )
                })
            })
            .map(|(index, _)| index);
        let Some(mut waiting) = position.and_then(|index| self.waiting.remove(index)) else {
            return (None, events);
        };
        self.last_owner[slot] = Some(waiting.job.owner());
        waiting.job.until = now + self.limits.execution_timeout;
        let id = waiting.job.id;
        self.running[slot] = Some(waiting.job);
        (
            Some(Dispatch {
                id,
                input: waiting.input,
            }),
            events,
        )
    }

    pub fn tick(&mut self, now: Instant) -> Vec<QueueEvent> {
        self.prune(|phase, until, item| {
            if item.deadline <= now {
                Some(StopReason::Deadline)
            } else if until <= now {
                Some(phase)
            } else {
                None
            }
        })
    }

    pub fn cancel(&mut self, subscriber: Subscriber) -> Vec<QueueEvent> {
        self.prune(|_, _, item| (item.id == subscriber).then_some(StopReason::Cancelled))
    }

    pub fn shutdown(&mut self) -> Vec<QueueEvent> {
        self.shutdown = true;
        self.prune(|_, _, _| Some(StopReason::Shutdown))
    }

    fn prune(
        &mut self,
        mut reason: impl FnMut(StopReason, Instant, &Subscription) -> Option<StopReason>,
    ) -> Vec<QueueEvent> {
        let mut events = Vec::new();
        self.waiting.retain_mut(|item| {
            let until = item.job.until;
            item.job.remove(
                |item| reason(StopReason::QueueTimeout, until, item),
                &mut events,
            );
            !item.job.subscribers.is_empty()
        });
        for job in self.running.iter_mut().flatten() {
            let until = job.until;
            let active = !job.subscribers.is_empty();
            job.remove(
                |item| reason(StopReason::ExecutionTimeout, until, item),
                &mut events,
            );
            if active && job.subscribers.is_empty() {
                events.push(QueueEvent::StopBackend(job.id));
            }
        }
        events
    }

    /// Call only on verified completion or an independently confirmed idle backend.
    /// Still live subscribers receive the result. Stale acknowledgments do nothing.
    pub fn finish_verified(
        &mut self,
        id: WorkId,
        now: Instant,
    ) -> (Vec<Subscriber>, Vec<QueueEvent>) {
        let mut events = self.tick(now);
        events.retain(|event| *event != QueueEvent::StopBackend(id));
        for slot in &mut self.running {
            if slot.as_ref().is_some_and(|job| job.id == id)
                && let Some(job) = slot.take()
            {
                return (
                    job.subscribers.into_iter().map(|item| item.id).collect(),
                    events,
                );
            }
        }
        (Vec::new(), events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(client: u64, number: u64, now: Instant) -> Submission<(u64, u64)> {
        Submission {
            subscriber: Subscriber {
                client,
                request: number,
            },
            lane: Lane::Cpu,
            priority: Priority::Interactive,
            key: None,
            deadline: now + Duration::from_secs(120),
            input: (client, number),
        }
    }

    #[test]
    fn dequeue_never_rebases_client_deadline_or_stalls_cpu_lane() {
        let now = Instant::now();
        let mut queue = Queue::new(Limits::default());
        let mut model = request(1, 1, now);
        model.deadline = now + Duration::from_millis(701);
        model.lane = Lane::Model;
        let id = queue.submit(model, now).unwrap();
        let dispatch = now + Duration::from_millis(700);
        assert_eq!(queue.dispatch(Lane::Model, dispatch).0.unwrap().id, id);
        assert!(queue.tick(dispatch).is_empty());
        let events = queue.tick(dispatch + Duration::from_millis(1));
        assert!(events.contains(&QueueEvent::StopBackend(id)));
        let cpu = queue.submit(request(2, 1, dispatch), dispatch).unwrap();
        assert_eq!(
            queue
                .dispatch(Lane::Cpu, dispatch + Duration::from_millis(2))
                .0
                .unwrap()
                .id,
            cpu
        );
        assert!(
            queue
                .dispatch(Lane::Model, dispatch + Duration::from_millis(2))
                .0
                .is_none()
        );
    }

    #[test]
    fn round_robin_keeps_each_of_ten_clients_moving() {
        let now = Instant::now();
        let mut queue = Queue::new(Limits::default());
        for client in (0..10).rev() {
            for req in 0..3 {
                queue.submit(request(client, req, now), now).unwrap();
            }
        }
        for req in 0..3 {
            for client in 0..10 {
                let (work, events) = queue.dispatch(Lane::Cpu, now);
                assert!(events.is_empty());
                let work = work.unwrap();
                assert_eq!(work.input, (client, req));
                assert_eq!(
                    queue.finish_verified(work.id, now).0,
                    [Subscriber {
                        client,
                        request: req
                    }]
                );
            }
        }
    }

    #[test]
    fn separates_lanes_and_promotes_old_background_work() {
        let now = Instant::now();
        let mut queue = Queue::new(Limits::default());
        let mut background = request(1, 1, now);
        background.priority = Priority::Background;
        let background = queue.submit(background, now).unwrap();
        let ahead = queue.submit(request(1, 2, now), now).unwrap();
        let mut model = request(2, 1, now);
        model.lane = Lane::Model;
        let model = queue.submit(model, now).unwrap();
        assert_eq!(queue.dispatch(Lane::Model, now).0.unwrap().id, model);
        assert_eq!(queue.dispatch(Lane::Cpu, now).0.unwrap().id, ahead);
        queue.finish_verified(ahead, now);
        let later = now + Duration::from_secs(30);
        queue.submit(request(2, 2, later), later).unwrap();
        assert_eq!(queue.dispatch(Lane::Cpu, later).0.unwrap().id, background);
    }

    #[test]
    fn shared_work_outlives_one_cancellation_and_keeps_lane_until_terminal_proof() {
        let now = Instant::now();
        let mut queue = Queue::new(Limits::default());
        let key = Some(WorkKey {
            authority: [1; 32],
            input: [2; 32],
        });
        let mut alice = request(1, 1, now);
        alice.key = key;
        let a = alice.subscriber;
        let id = queue.submit(alice, now).unwrap();
        assert_eq!(queue.dispatch(Lane::Cpu, now).0.unwrap().id, id);
        let mut bob = request(2, 1, now);
        bob.key = key;
        let b = bob.subscriber;
        assert_eq!(queue.submit(bob, now).unwrap(), id);
        assert_eq!(
            queue.cancel(a),
            [QueueEvent::Stopped(a, StopReason::Cancelled)]
        );
        assert_eq!(
            queue.cancel(b),
            [
                QueueEvent::Stopped(b, StopReason::Cancelled),
                QueueEvent::StopBackend(id)
            ]
        );
        assert!(queue.cancel(b).is_empty());
        let mut next = request(2, 2, now);
        next.key = key;
        let following = queue.submit(next, now).unwrap();
        assert_ne!(id, following);
        assert!(queue.dispatch(Lane::Cpu, now).0.is_none());
        assert!(queue.finish_verified(following, now).0.is_empty());
        assert!(queue.dispatch(Lane::Cpu, now).0.is_none());
        assert!(queue.finish_verified(id, now).0.is_empty());
        assert_eq!(queue.dispatch(Lane::Cpu, now).0.unwrap().id, following);
    }

    #[test]
    fn grants_with_different_authority_do_not_share_pending_slots() {
        let now = Instant::now();
        let mut queue = Queue::new(Limits {
            queued: 2,
            per_client: 1,
            ..Limits::default()
        });
        let mut first = request(1, 1, now);
        first.key = Some(WorkKey {
            authority: [1; 32],
            input: [2; 32],
        });
        let one = queue.submit(first, now).unwrap();
        let mut second = request(2, 1, now);
        second.key = Some(WorkKey {
            authority: [2; 32],
            input: [2; 32],
        });
        let two = queue.submit(second, now).unwrap();
        assert_ne!(one, two);
        assert_eq!(
            queue.submit(request(1, 1, now), now),
            Err(Rejection::DuplicateRequest)
        );
        assert_eq!(
            queue.submit(request(1, 2, now), now),
            Err(Rejection::Overloaded)
        );
        assert_eq!(
            queue.submit(request(3, 1, now), now),
            Err(Rejection::Overloaded)
        );
    }

    #[test]
    fn an_expired_subscriber_and_shutdown_keep_backend_ownership() {
        let now = Instant::now();
        let mut queue = Queue::new(Limits {
            queue_timeout: Duration::from_secs(2),
            execution_timeout: Duration::from_secs(6),
            ..Limits::default()
        });
        let mut early = request(1, 1, now);
        early.deadline = now + Duration::from_secs(1);
        early.key = Some(WorkKey {
            authority: [1; 32],
            input: [2; 32],
        });
        let subscriber = early.subscriber;
        let key = early.key;
        let id = queue.submit(early, now).unwrap();
        queue.dispatch(Lane::Cpu, now);
        let mut late = request(2, 1, now);
        late.key = key;
        let listener = late.subscriber;
        assert_eq!(queue.submit(late, now).unwrap(), id);
        let follower = request(3, 1, now);
        let waiting = follower.subscriber;
        queue.submit(follower, now).unwrap();
        assert_eq!(
            queue.tick(now + Duration::from_secs(1)),
            [QueueEvent::Stopped(subscriber, StopReason::Deadline)]
        );
        assert_eq!(
            queue.tick(now + Duration::from_secs(2)),
            [QueueEvent::Stopped(waiting, StopReason::QueueTimeout)]
        );
        assert_eq!(
            queue.tick(now + Duration::from_secs(6)),
            [
                QueueEvent::Stopped(listener, StopReason::ExecutionTimeout),
                QueueEvent::StopBackend(id)
            ]
        );
        assert!(queue.shutdown().is_empty());
        assert_eq!(
            queue.submit(request(4, 1, now), now),
            Err(Rejection::Shutdown)
        );
        assert!(
            queue
                .finish_verified(id, now + Duration::from_secs(6))
                .0
                .is_empty()
        );
    }
}
