//! A host capability, never a wire request. The session object belongs to
//! the authenticated local profile and cannot be recreated from its name.
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    InteractiveOffload,
    InteractivePreflight,
    MemoryLabPreflight,
    MemoryLabScore,
    MemoryLabRead,
    MemoryLabWrite,
}

impl Operation {
    fn controls_memory_lab(self) -> bool {
        !matches!(self, Self::InteractiveOffload | Self::InteractivePreflight)
    }

    fn phase(self) -> Phase {
        match self {
            Self::InteractiveOffload | Self::InteractivePreflight | Self::MemoryLabPreflight => {
                Phase::Preflight
            }
            Self::MemoryLabScore => Phase::Compute,
            Self::MemoryLabRead | Self::MemoryLabWrite => Phase::Network,
        }
    }
}

#[derive(Default)]
pub struct LocalSession(Arc<()>);

pub struct Grant {
    owner: Arc<()>,
    workspace: String,
    op: Operation,
    policy: Policy,
    start: Moment,
    lifetime_ms: u64,
    revoked: AtomicBool,
}

impl LocalSession {
    /// Trusted local consent boundary. No Desktop route, MCP method, settings
    /// input or Worker contract exposes this issuer. Disabled in real profiles.
    pub fn approve(
        &self,
        workspace: &str,
        op: Operation,
        policy: &Policy,
        at: Moment,
        lifetime_ms: u64,
    ) -> Option<Grant> {
        if workspace.is_empty()
            || workspace.len() > 512
            || !(1..=120_000).contains(&lifetime_ms)
            || policy.validate().is_err()
        {
            return None;
        }
        Some(Grant {
            owner: self.0.clone(),
            workspace: workspace.into(),
            op,
            policy: policy.clone(),
            start: at,
            lifetime_ms,
            revoked: AtomicBool::new(false),
        })
    }
}

impl Grant {
    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::Release)
    }
}

impl Governor {
    pub fn interactive(
        &mut self,
        at: Moment,
        owner: &LocalSession,
        workspace: &str,
        op: Operation,
        grant: &Grant,
    ) -> Decision {
        let scoped = Arc::ptr_eq(&grant.owner, &owner.0)
            && grant.workspace == workspace
            && grant.op == op
            && grant.policy == self.policy
            && !grant.revoked.load(Ordering::Acquire)
            && at
                .wall_ms
                .checked_sub(grant.start.wall_ms)
                .is_some_and(|dt| dt < grant.lifetime_ms)
            && at
                .monotonic_ms
                .checked_sub(grant.start.monotonic_ms)
                .is_some_and(|dt| dt < grant.lifetime_ms)
            && (op.phase() == Phase::Network
                || op.controls_memory_lab()
                || at.monotonic_ms >= self.throttle_until)
            && (!op.controls_memory_lab()
                || self
                    .sensors
                    .idle_s
                    .is_some_and(|idle| idle.is_finite() && idle >= 0.0));
        if !scoped {
            self.broker.revoke_compute();
            self.state = State::Paused;
            return Decision {
                run: false,
                reason: Some(Reason::UserActive),
            };
        }
        if op.phase() == Phase::Network {
            let gate = self.decide_inner(at, Phase::Network, true, Some(Network::Lan), true);
            let reason = gate.reason.or_else(|| {
                if self.admin_pause {
                    Some(Reason::AdminPause)
                } else if self.policy.strict_activity {
                    Some(Reason::StrictOperationUnbounded)
                } else if self.sensors.memory_pressure
                    == Some(kvalah_scheduler::MemoryPressure::Warning)
                {
                    Some(Reason::MemoryWarning)
                } else {
                    self.ram_floor(
                        at,
                        self.policy.storage_reserve_bytes().saturating_add(4 << 20),
                    )
                }
            });
            Decision {
                run: reason.is_none(),
                reason,
            }
        } else {
            self.decide_inner(at, op.phase(), true, None, true)
        }
    }
}

#[test]
fn no_idle_exception_leaks_into_other_authorities() {
    let mut g = Governor::new(Policy::default(), Ledger::default()).unwrap();
    g.enable_locally(true);
    let mut at = Moment {
        day: 1,
        minute: 0,
        monotonic_ms: 1,
        wall_ms: 1000,
    };
    let mut s = Sensors {
        ram_available_bytes: Some(4 << 30),
        ram_observed_at: Some(at.wall_ms),
        idle_s: Some(0.0),
        game: Some(false),
        on_battery: Some(false),
        vram_total_bytes: Some(3 << 30),
        vram_used_bytes: Some(0),
        ..Default::default()
    };
    g.set_sensors(s.clone());
    let session = LocalSession::default();
    let op = Operation::InteractiveOffload;
    let grant = session.approve("one", op, g.policy(), at, 900).unwrap();
    assert_eq!(
        g.decide(at, Phase::Admission, false, None).reason,
        Some(Reason::UserActive)
    );
    assert_eq!(
        g.decide(at, Phase::Preflight, true, None).reason,
        Some(Reason::UserActive)
    );
    assert!(g.interactive(at, &session, "one", op, &grant).run);
    assert!(!g.interactive(at, &session, "other", op, &grant).run);
    assert!(
        !g.interactive(at, &LocalSession::default(), "one", op, &grant)
            .run
    );
    assert!(
        !g.interactive(at, &session, "one", Operation::InteractivePreflight, &grant)
            .run
    );
    assert!(
        !g.interactive(
            Moment {
                wall_ms: 1900,
                ..at
            },
            &session,
            "one",
            op,
            &grant
        )
        .run
    );
    assert_eq!(
        g.decide(at, Phase::Admission, false, None).reason,
        Some(Reason::UserActive)
    );
    s.vram_used_bytes = Some(2 << 30);
    g.set_sensors(s.clone());
    assert_eq!(
        g.interactive(at, &session, "one", op, &grant).reason,
        Some(Reason::LowVram)
    );
    s.vram_used_bytes = Some(0);
    s.on_battery = Some(true);
    g.set_sensors(s.clone());
    assert_eq!(
        g.interactive(at, &session, "one", op, &grant).reason,
        Some(Reason::OnBattery)
    );
    s.on_battery = Some(false);
    g.set_sensors(s.clone());
    g.account(at, 14_400_000, 0, 0, 0, None);
    assert_eq!(
        g.interactive(at, &session, "one", op, &grant).reason,
        Some(Reason::DailyBudget)
    );
    s.temperature_c = Some(91.0);
    g.set_sensors(s);
    assert_eq!(
        g.interactive(at, &session, "one", op, &grant).reason,
        Some(Reason::Temperature)
    );
    grant.revoke();
    at.monotonic_ms += 1;
    assert_eq!(
        g.interactive(at, &session, "one", op, &grant).reason,
        Some(Reason::UserActive)
    );
}

#[test]
fn lab_network_right_never_grants_compute_or_bypasses_metering() {
    let policy = Policy {
        gpu_target_pct: 0,
        ..Policy::default()
    };
    let mut governor = Governor::new(policy.clone(), Ledger::default()).unwrap();
    let owner = LocalSession::default();
    let at = Moment {
        wall_ms: 10,
        monotonic_ms: 10,
        day: 1,
        minute: 30,
    };
    let read = Operation::MemoryLabRead;
    let grant = owner
        .approve("scoped-network", read, &policy, at, 120_000)
        .unwrap();
    governor.set_sensors(Sensors {
        idle_s: Some(0.0),
        game: Some(false),
        on_battery: Some(false),
        ram_available_bytes: Some(8 << 30),
        ram_observed_at: Some(at.wall_ms),
        ..Sensors::default()
    });
    assert!(
        governor
            .interactive(at, &owner, "scoped-network", read, &grant)
            .run
    );
    assert!(
        !governor
            .interactive(
                at,
                &owner,
                "scoped-network",
                Operation::MemoryLabScore,
                &grant
            )
            .run
    );
    governor.sensors.metered = true;
    assert_eq!(
        governor
            .interactive(at, &owner, "scoped-network", read, &grant)
            .reason,
        Some(Reason::MeteredNetwork)
    );
    governor.sensors.metered = false;
    governor.sensors.idle_s = None;
    assert!(
        !governor
            .interactive(at, &owner, "scoped-network", read, &grant)
            .run
    );
    grant.revoke();
    governor.sensors.idle_s = Some(0.0);
    assert!(
        !governor
            .interactive(at, &owner, "scoped-network", read, &grant)
            .run
    );
}
