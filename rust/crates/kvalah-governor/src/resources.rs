use kvalah_core::Sha256Digest;
use kvalah_scheduler::Workload;
use serde::{Deserialize, Serialize};

/// Resources admitted by one host authority. Unified allocations and ordinary
/// RAM share `ram_bytes` capacity on Apple Silicon.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    pub cpu_millicores: u64,
    pub gpu_slots: u64,
    pub ram_bytes: u64,
    pub unified_bytes: u64,
    pub vram_bytes: u64,
    pub traffic_bytes: u64,
    pub transfers: u64,
}

impl Resources {
    pub(crate) fn dimensions(self) -> [u64; 8] {
        [
            self.cpu_millicores,
            self.gpu_slots,
            self.ram_bytes,
            self.unified_bytes,
            self.ram_bytes.saturating_add(self.unified_bytes),
            self.vram_bytes,
            self.traffic_bytes,
            self.transfers,
        ]
    }

    pub(crate) fn limits(self) -> [u64; 8] {
        let mut limits = self.dimensions();
        limits[4] = self.ram_bytes;
        limits
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Demand {
    pub resources: Resources,
    pub priority: u8,
    pub preemptible: bool,
    pub resident_model: Option<Sha256Digest>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourcePermit {
    pub(crate) job: String,
    pub(crate) workload: Workload,
    pub(crate) generation: u64,
    pub(crate) signed_storage: bool,
}

pub(crate) enum ResourceScope {
    General(Workload),
    SignedStorage,
}

impl From<Workload> for ResourceScope {
    fn from(value: Workload) -> Self {
        Self::General(value)
    }
}

impl ResourcePermit {
    pub fn job(&self) -> &str {
        &self.job
    }

    pub fn workload(&self) -> Workload {
        self.workload
    }
}
