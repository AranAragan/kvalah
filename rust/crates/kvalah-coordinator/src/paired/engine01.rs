//! Closed laboratory contract. Unknown tasks fail on pre-engine workers too.
pub mod adam;
pub mod placement;
pub mod sync_continue;
pub mod tail;
use super::{Job, ensure, io};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Algorithm {
    Numpy,
    RustAdam,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Plan {
    pub members: usize,
    pub algorithm: Algorithm,
}

impl Plan {
    pub fn parse(job: &Job) -> io::Result<Self> {
        let members = match job.task.as_str() {
            "engine01-1" => 1,
            "engine01-2m" => 2,
            "engine01-3" => 3,
            _ => return Err(super::reject("unsupported engine contract")),
        };
        ensure(
            job.experiment.starts_with("engine01-")
                && job.experiment.len() > 9
                && job.limit == 1
                && job.seed == 39017
                && job.generation > 0,
            "invalid engine manifest",
        )?;
        let algorithm = match job.prompt.as_str() {
            "engine01-r1" => Algorithm::Numpy,
            "engine01-export" if members == 1 => Algorithm::RustAdam,
            name if tail::fingerprint(name).is_some() => Algorithm::RustAdam,
            "engine01-r2" | "engine01-r3" => Algorithm::RustAdam,
            _ => return Err(super::reject("unsupported engine operation")),
        };
        ensure(
            members != 2 || job.prompt == "engine01-r2" || tail::fingerprint(&job.prompt).is_some(),
            "apple pair profile",
        )?;
        Ok(Self { members, algorithm })
    }

    /// Full resident FP16 weights plus headroom for activations, autograd,
    /// allocator and local FP32 state. The owner's reserve is additional.
    pub fn fits(free: u64, reserve: u64) -> bool {
        free.checked_sub(reserve)
            .is_some_and(|n| n >= Self::REQUIRED)
    }
    pub const REQUIRED: u64 = 988_097_824 + (768 << 20) + 4 * 114_688;
}

impl Job {
    pub fn engine01(&self) -> bool {
        matches!(
            self.task.as_str(),
            "engine01-1" | "engine01-2m" | "engine01-3"
        )
    }
    pub fn ticket_data(&self) -> bool {
        self.ticket_trial() || self.engine01()
    }
    pub fn cohort_size(&self) -> Option<usize> {
        if self.queue01() {
            return self.queued_hosts().ok();
        }
        if self.engine01() {
            return Plan::parse(self).ok().map(|p| p.members);
        }
        self.task.strip_prefix("cohort-")?.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_legacy_crossovers_and_unknown_version() {
        let job = Job {
            task: "engine01-1".into(),
            experiment: "engine01-example".into(),
            generation: 1,
            seed: 39017,
            limit: 1,
            prompt: "engine01-r1".into(),
        };
        job.validate().unwrap();
        assert_eq!(job.cohort_size(), Some(1));
        assert!(job.ticket_data() && !job.ticket_trial());
        for (key, bad) in [
            ("task", "engine02-1"),
            ("task", "engine01-2"),
            ("task", "cohort-1"),
            ("experiment", "route-043-legacy"),
            ("prompt", "engine02-r1"),
            ("prompt", "perf-A-4"),
        ] {
            let mut v = serde_json::to_value(&job).unwrap();
            v[key] = bad.into();
            assert!(
                serde_json::from_value::<Job>(v)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        let mut other = job;
        other.task = "engine01-3".into();
        assert_eq!(other.cohort_size(), Some(3));
        other.seed += 1;
        assert!(other.validate().is_err());
    }
    #[test]
    fn reserve_is_never_working_memory() {
        assert!(Plan::fits(Plan::REQUIRED + 1, 1));
        assert!(!Plan::fits(Plan::REQUIRED, 1));
        assert!(!Plan::fits(1, u64::MAX));
        assert!(!Plan::fits(u64::MAX, u64::MAX));
    }
}
