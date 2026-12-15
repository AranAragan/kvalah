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
            && at.monotonic_ms >= self.throttle_until;
        if !scoped {
            self.broker.revoke_compute();
            self.state = State::Paused;
            return Decision {
                run: false,
                reason: Some(Reason::UserActive),
            };
        }
        self.decide_inner(at, Phase::Preflight, true, None, true)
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
