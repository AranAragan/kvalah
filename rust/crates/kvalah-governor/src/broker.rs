use kvalah_core::{ErrorCode, KvalahError, Result};
use kvalah_scheduler::Workload;
use std::collections::HashMap;

const MAX_HELD: usize = 256;
const MAX_PERMIT_MS: u64 = 120_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Permit {
    resource: String,
    job: String,
    workload: Workload,
    generation: u64,
    deadline: u64,
}

impl Permit {
    pub fn job(&self) -> &str {
        &self.job
    }
    pub fn workload(&self) -> Workload {
        self.workload
    }
    pub fn deadline(&self) -> u64 {
        self.deadline
    }
}

#[derive(Default)]
pub(crate) struct Broker {
    generation: u64,
    held: HashMap<String, Permit>,
    cancelled: HashMap<String, u64>,
}

impl Broker {
    pub fn reserve(
        &mut self,
        resource: &str,
        job: &str,
        workload: Workload,
        now: u64,
        deadline: u64,
    ) -> Result<Permit> {
        self.reap(now);
        if resource.is_empty()
            || resource.len() > 128
            || job.is_empty()
            || job.len() > 128
            || deadline <= now
            || deadline - now > MAX_PERMIT_MS
        {
            return Err(KvalahError::new(
                ErrorCode::InvalidSchema,
                "invalid compute permit",
            ));
        }
        if self.cancelled.contains_key(job) {
            return Err(KvalahError::new(
                ErrorCode::Stopped,
                "the job was cancelled",
            ));
        }
        if self.held.contains_key(resource) || self.held.values().any(|permit| permit.job == job) {
            return Err(KvalahError::new(
                ErrorCode::Conflict,
                "a compute permit is already held",
            ));
        }
        if self.held.len() >= MAX_HELD || self.held.len() + self.cancelled.len() >= 4096 {
            return Err(KvalahError::new(
                ErrorCode::RateLimited,
                "compute permit capacity reached",
            ));
        }
        self.generation = self.generation.checked_add(1).ok_or_else(|| {
            KvalahError::new(ErrorCode::Unavailable, "permit generation exhausted")
        })?;
        let permit = Permit {
            resource: resource.into(),
            job: job.into(),
            workload,
            generation: self.generation,
            deadline,
        };
        self.held.insert(permit.resource.clone(), permit.clone());
        Ok(permit)
    }

    pub fn reap(&mut self, now: u64) {
        self.held.retain(|_, p| p.deadline > now);
        self.cancelled.retain(|_, deadline| *deadline > now);
    }

    pub fn active(&self, permit: &Permit, now: u64) -> bool {
        permit.deadline > now && self.held.get(&permit.resource) == Some(permit)
    }

    pub fn release(&mut self, permit: &Permit) -> bool {
        if self.held.get(&permit.resource) != Some(permit) {
            return false;
        }
        self.held.remove(&permit.resource);
        true
    }

    pub fn cancel(&mut self, permit: &Permit) -> bool {
        if !self.release(permit) {
            return false;
        }
        self.cancelled.insert(permit.job.clone(), permit.deadline);
        true
    }

    pub fn revoke_all(&mut self) {
        self.held.clear();
    }

    pub fn busy(&self) -> bool {
        !self.held.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom::{
        sync::{Arc, Mutex},
        thread,
    };

    #[test]
    fn loom_permit_exclusivity_and_stale_release() {
        loom::model(|| {
            let broker = Arc::new(Mutex::new(Broker::default()));
            let one = broker.clone();
            let two = broker.clone();
            let first = thread::spawn(move || {
                one.lock()
                    .unwrap()
                    .reserve("gpu", "first", Workload::Training, 10, 20)
                    .ok()
            });
            let second = thread::spawn(move || {
                two.lock()
                    .unwrap()
                    .reserve("gpu", "second", Workload::Evaluation, 10, 20)
                    .ok()
            });
            let a = first.join().unwrap();
            let b = second.join().unwrap();
            assert_eq!(a.is_some() as u8 + b.is_some() as u8, 1);
            let stale = a.or(b).unwrap();
            let mut broker = broker.lock().unwrap();
            assert!(!broker.active(&stale, 20));
            let next = broker
                .reserve("gpu", "retry", Workload::Inference, 20, 30)
                .unwrap();
            assert!(!broker.release(&stale));
            assert!(broker.active(&next, 21));
            assert!(broker.cancel(&next));
            assert_eq!(
                broker
                    .reserve("gpu", "retry", Workload::Inference, 21, 30)
                    .unwrap_err()
                    .code,
                ErrorCode::Stopped
            );
        });
    }
}
