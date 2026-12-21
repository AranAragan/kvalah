//! Short local MT01 rights derived from one finite, already enrolled profile.
use crate::ownership::lab::{ActiveConsent, LabRole, Session};
use kvalah_governor::{
    Decision, Governor, Moment, Policy,
    interactive::{Grant, LocalSession, Operation},
};
use kvalah_platform::cpu_load::{CpuTicks, sample};
use std::{
    io,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_CPU_AGE: Duration = Duration::from_secs(1);
const CPU_POLL: Duration = if cfg!(target_os = "macos") {
    Duration::from_secs(1)
} else {
    Duration::from_millis(250)
};
const FIRST_CPU_INTERVAL: Duration = if cfg!(target_os = "macos") {
    Duration::from_millis(1050)
} else {
    Duration::from_millis(80)
};

fn unavailable() -> io::Error {
    io::Error::other("fresh MT01 host load unavailable")
}

pub(super) struct Runtime {
    policy: ActiveConsent,
    owner: LocalSession,
    workspace: String,
    grants: Vec<(Operation, Grant, u64)>,
    expires: Instant,
    sample: CpuTicks,
    last_cpu_poll: Instant,
    cpu_pct: (Instant, u8),
    gpu: u8,
    raised: Instant,
    idle_last: Option<bool>,
    cpu: bool,
}

impl Runtime {
    pub(super) fn new(session: &Session, config_pin: &str) -> io::Result<Option<Self>> {
        let Some(policy) = session.active.clone() else {
            return Ok(None);
        };
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| unavailable())?;
        let remaining = Duration::from_secs(session.expires)
            .checked_sub(wall)
            .filter(|value| !value.is_zero())
            .ok_or_else(unavailable)?;
        let expires = Instant::now() + remaining;
        // Two different kernel samples are required before any local
        // execution starts. macOS can legitimately repeat a cached sample.
        let mut measured = sample()?;
        let mut cpu_pct = None;
        for _ in 0..2 {
            std::thread::sleep(FIRST_CPU_INTERVAL);
            if Instant::now() >= expires {
                return Err(unavailable());
            }
            let next = sample()?;
            if next != measured {
                cpu_pct = next.busy_percent_since(&measured);
                measured = next;
                break;
            }
        }
        let cpu_pct = cpu_pct.ok_or_else(unavailable)?;
        let now = Instant::now();
        Ok(Some(Self {
            policy,
            owner: LocalSession::default(),
            workspace: format!("mt01/{config_pin}/{}", session.generation),
            grants: Vec::with_capacity(4),
            expires,
            sample: measured,
            last_cpu_poll: now,
            cpu_pct: (now, cpu_pct),
            gpu: 0,
            raised: now,
            idle_last: None,
            cpu: false,
        }))
    }

    pub(super) fn observe(
        &mut self,
        gpu_busy: Option<u32>,
        limits: &Policy,
        real_idle: bool,
    ) -> io::Result<()> {
        if self.last_cpu_poll.elapsed() >= CPU_POLL {
            let ticks = sample()?;
            self.last_cpu_poll = Instant::now();
            // A repeated kernel snapshot never refreshes our timestamp.
            if ticks != self.sample {
                let measured = ticks
                    .busy_percent_since(&self.sample)
                    .ok_or_else(unavailable)?;
                self.sample = ticks;
                self.cpu_pct = (self.last_cpu_poll, measured);
            }
        }
        if self.cpu_pct.0.elapsed() >= MAX_CPU_AGE {
            return Err(unavailable());
        }
        let now = Instant::now();
        let busy = self.cpu_pct.1;
        // Count all observed utilization as unavailable. The conservative
        // margin absorbs sampling delay and the next submitted batch.
        let remaining = |observed: u8| 80u8.saturating_sub(observed);
        let logical_cpus = std::thread::available_parallelism()
            .map_err(|_| unavailable())?
            .get();
        let process_share = 100usize.div_ceil(logical_cpus) as u8;
        self.cpu = limits.cpu_target_pct.min(remaining(busy)) >= process_share;
        if let Some(current) = gpu_busy {
            let current = u8::try_from(current)
                .ok()
                .filter(|p| *p <= 100)
                .ok_or_else(unavailable)?;
            let target = if self.cpu {
                limits.gpu_target_pct.min(remaining(current))
            } else {
                0
            };
            let share = next_gpu_share(
                self.gpu,
                target,
                self.idle_last,
                real_idle,
                self.raised.elapsed(),
            );
            if share != self.gpu {
                self.gpu = share;
                self.raised = now;
            }
            self.idle_last = Some(real_idle);
        }
        Ok(())
    }

    pub(super) fn cpu_available(&self) -> bool {
        self.cpu
    }

    #[cfg(windows)]
    pub(super) fn gpu_share(&self) -> Option<u8> {
        (self.gpu > 0).then_some(self.gpu)
    }

    pub(super) fn gate(
        &mut self,
        role: LabRole,
        network: bool,
        at: Moment,
        governor: &mut Governor,
    ) -> io::Result<Decision> {
        self.policy.includes(role, governor.policy())?;
        let remaining = self
            .expires
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(unavailable)?;
        let operation = match (network, role) {
            (true, LabRole::Write) => Operation::MemoryLabWrite,
            (true, LabRole::Preflight | LabRole::Read) => Operation::MemoryLabRead,
            (false, LabRole::Preflight) => Operation::MemoryLabPreflight,
            (false, LabRole::Score) => Operation::MemoryLabScore,
            _ => return Err(unavailable()),
        };
        // Callers verify the unchanged local consent and revocation first.
        // No wire message can create or renew this in-process right.
        self.grants.retain(|(_, _, until)| *until > at.monotonic_ms);
        // Preflight can authorize either local preparation or a network read.
        // The role check above still applies when an operation grant is reused.
        if !self.grants.iter().any(|(op, _, _)| *op == operation) {
            let ttl = (remaining.as_millis() as u64).min(90_000);
            let grant = self
                .owner
                .approve(&self.workspace, operation, governor.policy(), at, ttl)
                .ok_or_else(unavailable)?;
            self.grants
                .push((operation, grant, at.monotonic_ms.saturating_add(ttl)));
        }
        let (_, grant, _) = self
            .grants
            .iter()
            .find(|(op, _, _)| *op == operation)
            .ok_or_else(unavailable)?;
        Ok(governor.interactive(at, &self.owner, &self.workspace, operation, grant))
    }
}

// Preserve the ordinary cold-start share after a fresh idle observation.
// Activity appearing during a run immediately re-enters the conservative ramp.
fn next_gpu_share(
    previous: u8,
    target: u8,
    was_idle: Option<bool>,
    idle: bool,
    elapsed: Duration,
) -> u8 {
    if was_idle.is_none() && idle {
        return target;
    }
    if was_idle == Some(true) && !idle {
        return target.min(5);
    }
    if target <= previous {
        return target;
    }
    if previous == 0 || elapsed >= Duration::from_secs(1) {
        return target.min(previous.saturating_add(5));
    }
    previous
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_and_network_preflight_require_their_own_operations() {
        use kvalah_governor::{Ledger, Sensors};

        let now = Instant::now();
        let at = Moment {
            day: 1,
            minute: 30,
            wall_ms: 10,
            monotonic_ms: 10,
        };
        let policy = Policy::default();
        let permission = serde_json::from_value(serde_json::json!({
            "policy": crate::ownership::lab::digest(&serde_json::to_vec(&policy).unwrap()),
            "roles": ["preflight"],
        }))
        .unwrap();
        let mut runtime = Runtime {
            policy: permission,
            owner: LocalSession::default(),
            workspace: "mt01/test".into(),
            grants: Vec::new(),
            expires: now + Duration::from_secs(30),
            sample: sample().unwrap(),
            last_cpu_poll: now,
            cpu_pct: (now, 0),
            gpu: 0,
            raised: now,
            idle_last: None,
            cpu: false,
        };
        let mut governor = Governor::new(policy, Ledger::default()).unwrap();
        governor.enable_locally(true);
        governor.set_sensors(Sensors {
            ram_available_bytes: Some(8 << 30),
            ram_observed_at: Some(at.wall_ms),
            idle_s: Some(0.0),
            game: Some(false),
            on_battery: Some(false),
            vram_total_bytes: Some(8 << 30),
            vram_used_bytes: Some(0),
            ..Sensors::default()
        });
        assert!(
            runtime
                .gate(LabRole::Preflight, false, at, &mut governor)
                .unwrap()
                .run
        );
        assert!(
            runtime
                .gate(LabRole::Preflight, true, at, &mut governor)
                .unwrap()
                .run
        );
        assert!(
            runtime
                .gate(LabRole::Read, true, at, &mut governor)
                .is_err()
        );
        assert!(
            runtime
                .gate(LabRole::Score, false, at, &mut governor)
                .is_err()
        );
    }
    #[test]
    fn cold_idle_uses_observed_room_and_real_activity_reduces_it() {
        let start = Duration::ZERO;
        assert_eq!(next_gpu_share(0, 25, None, true, start), 25);
        assert_eq!(next_gpu_share(0, 25, None, false, start), 5);
        assert_eq!(next_gpu_share(25, 25, Some(true), false, start), 5);
        assert_eq!(next_gpu_share(5, 25, Some(false), true, start), 5);
        assert_eq!(
            next_gpu_share(5, 25, Some(false), true, Duration::from_secs(1)),
            10
        );
        assert_eq!(next_gpu_share(20, 2, Some(true), true, start), 2);
    }
}
