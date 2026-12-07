use crate::resources::{Demand, ResourcePermit, ResourceScope, Resources};
use kvalah_core::{ErrorCode, KvalahError, Result, Sha256Digest};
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
    reservations: HashMap<u64, Reservation>,
}

struct Reservation {
    permit: ResourcePermit,
    demand: Demand,
    deadline: u64,
    yielding: bool,
}

impl Broker {
    fn next_generation(&mut self) -> Result<u64> {
        self.generation = self.generation.checked_add(1).ok_or_else(|| {
            KvalahError::new(ErrorCode::Unavailable, "permit generation exhausted")
        })?;
        Ok(self.generation)
    }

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
        if !self.reservations.is_empty()
            || self.held.contains_key(resource)
            || self.held.values().any(|permit| permit.job == job)
        {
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
        let permit = Permit {
            resource: resource.into(),
            job: job.into(),
            workload,
            generation: self.next_generation()?,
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
        for reserved in self.reservations.values_mut() {
            reserved.yielding = true;
        }
    }

    pub fn revoke_compute(&mut self) {
        self.held
            .retain(|_, permit| permit.workload == Workload::ModelTransfer);
        for reserved in self.reservations.values_mut() {
            if reserved.permit.workload != Workload::ModelTransfer {
                reserved.yielding = true;
            }
        }
    }

    pub fn busy(&self) -> bool {
        !self.held.is_empty() || !self.reservations.is_empty()
    }

    pub fn reserve_resources(
        &mut self,
        job: &str,
        scope: impl Into<ResourceScope>,
        demand: Demand,
        capacity: Resources,
        now: u64,
        deadline: u64,
    ) -> Result<ResourcePermit> {
        self.reap(now);
        let requested = demand.resources.dimensions();
        if job.is_empty()
            || job.len() > 128
            || requested == [0; 8]
            || deadline <= now
            || deadline - now > MAX_PERMIT_MS
            || demand
                .resources
                .ram_bytes
                .checked_add(demand.resources.unified_bytes)
                .is_none()
        {
            return Err(KvalahError::new(
                ErrorCode::InvalidSchema,
                "invalid resource lease",
            ));
        }
        if self.cancelled.contains_key(job) {
            return Err(KvalahError::new(
                ErrorCode::Stopped,
                "the job was cancelled",
            ));
        }
        if self.reservations.len() >= MAX_HELD {
            return Err(KvalahError::new(
                ErrorCode::RateLimited,
                "resource lease capacity reached",
            ));
        }
        if !self.held.is_empty()
            || self
                .reservations
                .values()
                .any(|reservation| reservation.permit.job == job)
        {
            return Err(KvalahError::new(
                ErrorCode::Conflict,
                "resource owner already holds a permit",
            ));
        }
        let mut remaining = capacity.limits();
        let used = self
            .reservations
            .values()
            .map(|r| r.demand.resources.dimensions());
        for amounts in used.chain(std::iter::once(requested)) {
            for (left, amount) in remaining.iter_mut().zip(amounts) {
                *left = left.checked_sub(amount).ok_or_else(|| {
                    KvalahError::new(ErrorCode::Conflict, "resources are occupied")
                })?;
            }
        }
        let (workload, signed_storage) = match scope.into() {
            ResourceScope::General(workload) => (workload, false),
            ResourceScope::SignedStorage => (Workload::ModelTransfer, true),
        };
        let permit = ResourcePermit {
            job: job.into(),
            workload,
            generation: self.next_generation()?,
            signed_storage,
        };
        self.reservations.insert(
            permit.generation,
            Reservation {
                permit: permit.clone(),
                demand,
                deadline,
                yielding: false,
            },
        );
        Ok(permit)
    }

    pub fn request_yield(&mut self, priority: u8) -> usize {
        let mut requested = 0;
        for reservation in self.reservations.values_mut() {
            if !reservation.yielding
                && reservation.demand.preemptible
                && reservation.demand.priority < priority
            {
                reservation.yielding = true;
                requested += 1;
            }
        }
        requested
    }

    pub fn resource_active(&self, permit: &ResourcePermit, now: u64) -> bool {
        self.reservations
            .get(&permit.generation)
            .is_some_and(|r| &r.permit == permit && !r.yielding && r.deadline > now)
    }

    pub fn demand(&self, permit: &ResourcePermit) -> Option<Demand> {
        self.reservations
            .get(&permit.generation)
            .filter(|reservation| &reservation.permit == permit)
            .map(|reservation| reservation.demand)
    }

    pub fn renew_resources(&mut self, permit: &ResourcePermit, now: u64, deadline: u64) -> bool {
        if !self.resource_active(permit, now) || deadline <= now || deadline - now > MAX_PERMIT_MS {
            return false;
        }
        let current = self
            .reservations
            .get_mut(&permit.generation)
            .expect("checked reservation");
        current.deadline = current.deadline.max(deadline);
        true
    }

    pub fn resident_model(&self, permit: &ResourcePermit) -> Option<Sha256Digest> {
        self.reservations
            .get(&permit.generation)
            .filter(|r| &r.permit == permit)
            .and_then(|r| r.demand.resident_model)
    }

    pub fn release_quiesced(&mut self, permit: &ResourcePermit) -> bool {
        if self
            .reservations
            .get(&permit.generation)
            .is_some_and(|r| &r.permit == permit)
        {
            self.reservations.remove(&permit.generation);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom::{
        sync::{Arc, Mutex},
        thread,
    };
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn unified_and_host_ram_use_the_same_capacity(host in 1u64..65536, unified in 0u64..65536, ram in 1u64..65536) {
            let mut broker = Broker::default();
            let cap = Resources {ram_bytes:host,unified_bytes:host,..Resources::default()};
            let demand = Demand {resources:Resources {ram_bytes:ram,unified_bytes:unified,..Resources::default()},
                priority:0,preemptible:true,resident_model:None};
            let admitted = broker.reserve_resources("same-host",Workload::Training,demand,cap,1,2).is_ok();
            prop_assert_eq!(admitted,ram+unified<=host);
        }
    }

    #[test]
    fn foreground_waits_for_quiescence_and_unified_memory_release() {
        let capacity = Resources {
            cpu_millicores: 1000,
            gpu_slots: 1,
            ram_bytes: 100,
            unified_bytes: 100,
            traffic_bytes: 500,
            transfers: 1,
            ..Resources::default()
        };
        let model = "1".repeat(64).parse().unwrap();
        for (background, foreground) in [
            (Workload::Training, Workload::Inference),
            (Workload::Evaluation, Workload::Offload),
        ] {
            let mut broker = Broker::default();
            let low = Demand {
                resources: Resources {
                    gpu_slots: 1,
                    unified_bytes: 75,
                    ..Resources::default()
                },
                priority: 1,
                preemptible: true,
                resident_model: Some(model),
            };
            let high = Demand {
                resources: Resources {
                    ram_bytes: 30,
                    ..Resources::default()
                },
                priority: 2,
                preemptible: false,
                resident_model: None,
            };
            let first = broker
                .reserve_resources("background", background, low, capacity, 10, 30)
                .unwrap();
            assert_eq!(broker.resident_model(&first), Some(model));
            assert_eq!(broker.request_yield(high.priority), 1);
            assert!(!broker.resource_active(&first, 12));
            assert!(!broker.renew_resources(&first, 12, 40));
            assert!(
                broker
                    .reserve_resources("foreground", foreground, high, capacity, 31, 50)
                    .is_err()
            );
            assert!(broker.release_quiesced(&first));
            let second = broker
                .reserve_resources("foreground", foreground, high, capacity, 32, 50)
                .unwrap();
            assert!(!broker.release_quiesced(&first));
            assert!(broker.resource_active(&second, 33));
        }
    }

    #[test]
    fn typed_and_legacy_claims_share_one_allocator() {
        let mut broker = Broker::default();
        let demand = Demand {
            resources: Resources {
                traffic_bytes: 20,
                transfers: 1,
                ..Resources::default()
            },
            priority: 1,
            preemptible: true,
            resident_model: None,
        };
        let lease = broker
            .reserve_resources(
                "download",
                Workload::ModelTransfer,
                demand,
                demand.resources,
                1,
                10,
            )
            .unwrap();
        assert!(
            broker
                .reserve_resources(
                    "another",
                    Workload::Offload,
                    demand,
                    demand.resources,
                    2,
                    10
                )
                .is_err()
        );
        assert!(
            broker
                .reserve("gpu", "legacy", Workload::Training, 2, 10)
                .is_err()
        );
        assert!(broker.release_quiesced(&lease));
        let legacy = broker
            .reserve("gpu", "legacy", Workload::Training, 3, 10)
            .unwrap();
        assert!(
            broker
                .reserve_resources(
                    "load",
                    Workload::ModelLoading,
                    demand,
                    demand.resources,
                    4,
                    10
                )
                .is_err()
        );
        assert!(broker.release(&legacy));
    }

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
