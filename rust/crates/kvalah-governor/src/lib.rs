#![forbid(unsafe_code)]

mod broker;
pub mod interactive;
mod policy;

pub use broker::Permit;
pub use policy::{Policy, Profile};
mod resources;
use resources::ResourceScope;
pub use resources::{Demand, ResourcePermit, Resources};

use broker::Broker;
use kvalah_core::{ErrorCode, KvalahError, Result};
use kvalah_scheduler::{DeviceSnapshot, MemoryPressure, Requirement, Workload, admit};
use policy::GIB;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Moment {
    pub wall_ms: u64,
    pub monotonic_ms: u64,
    /// Local calendar day derived from the trusted clock before calling the policy.
    pub day: u32,
    pub minute: u16,
}

#[cfg(test)]
mod transfer_tests {
    use super::*;

    fn setup() -> (Governor, Moment, Sensors) {
        let policy = Policy {
            only_ac: false,
            gpu_target_pct: 0,
            ..Policy::default()
        };
        let mut governor = Governor::new(policy, Ledger::default()).unwrap();
        governor.enable_locally(true);
        let now = Moment {
            wall_ms: 100_000,
            monotonic_ms: 50_000,
            day: 1,
            minute: 60,
        };
        let sensors = Sensors {
            on_battery: Some(false),
            ram_observed_at: Some(now.wall_ms),
            ram_available_bytes: Some(2 * GIB),
            idle_s: Some(600.0),
            game: Some(false),
            ..Sensors::default()
        };
        (governor, now, sensors)
    }

    #[test]
    fn each_payload_size_obeys_the_exact_available_memory_boundary() {
        let (mut governor, now, mut sensors) = setup();
        for chunk in [16_u64, 32, 256, 512] {
            let buffer = (8 << 20) + 4 * (chunk << 10);
            for (extra, allowed) in [(-1, false), (0, true), (1, true)] {
                sensors.ram_available_bytes = Some((2 * GIB + buffer).saturating_add_signed(extra));
                governor.set_sensors(sensors.clone());
                assert!(governor.transfer_decision(now, 0).run);
                assert_eq!(governor.transfer_decision(now, buffer).run, allowed);
                assert_eq!(governor.transfer_buffer_limit(now) >= buffer, allowed);
            }
        }
        sensors.ram_observed_at = Some(now.wall_ms - 20_001);
        governor.set_sensors(sensors);
        assert_eq!(
            governor.transfer_decision(now, 1 << 20).reason,
            Some(Reason::SensorUnavailableMemory)
        );
        assert_eq!(governor.transfer_buffer_limit(now), 0);
    }

    #[test]
    fn a_configured_battery_floor_requires_a_valid_battery_percentage() {
        let (mut governor, now, mut sensors) = setup();
        sensors.on_battery = Some(true);
        for (level, reason) in [
            (None, Some(Reason::SensorUnavailablePower)),
            (Some(101.0), Some(Reason::SensorUnavailablePower)),
            (
                Some(governor.policy().battery_floor_pct - 1.0),
                Some(Reason::BatteryFloor),
            ),
            (Some(governor.policy().battery_floor_pct), None),
        ] {
            sensors.battery_pct = level;
            governor.set_sensors(sensors.clone());
            assert_eq!(governor.transfer_decision(now, 0).reason, reason);
        }
    }

    #[test]
    fn legacy_floor_is_preserved_and_only_signed_storage_can_opt_into_a_separate_reserve() {
        let (mut governor, now, mut sensors) = setup();
        let legacy: Policy =
            serde_json::from_value(serde_json::json!({"min_free_ram_gib":2.0})).unwrap();
        assert_eq!(legacy.storage_reserve_bytes(), 2 * GIB);
        assert!(
            serde_json::to_value(&legacy)
                .unwrap()
                .get("storage_free_ram_mib")
                .is_none()
        );
        let mut split = governor.policy().clone();
        split.storage_free_ram_mib = Some(1024);
        let revision = split.revision;
        governor.set_policy(split, revision).unwrap();
        sensors.ram_available_bytes = Some(GIB + (10 << 20));
        governor.set_sensors(sensors.clone());
        assert!(governor.signed_storage_decision(now, 10 << 20).run);
        assert_eq!(
            governor.transfer_decision(now, 0).reason,
            Some(Reason::LowMemory)
        );
        assert_eq!(
            governor.observe_admission(now).reason,
            Some(Reason::LowMemory)
        );

        let demand = Demand {
            resources: Resources {
                ram_bytes: 10 << 20,
                transfers: 1,
                ..Resources::default()
            },
            priority: 0,
            preemptible: true,
            resident_model: None,
        };
        let permit = governor
            .broker
            .reserve_resources(
                "signed-storage",
                ResourceScope::SignedStorage,
                demand,
                demand.resources,
                now.monotonic_ms,
                now.monotonic_ms + 30,
            )
            .unwrap();
        sensors.ram_available_bytes = Some(GIB);
        governor.set_sensors(sensors.clone());
        assert!(governor.renew_resources(&permit, now, now.monotonic_ms + 60));
        assert_eq!(
            governor.signed_storage_decision(now, 10 << 20).reason,
            Some(Reason::LowMemory)
        );
        sensors.memory_pressure = Some(MemoryPressure::Critical);
        governor.set_sensors(sensors);
        assert!(!governor.renew_resources(&permit, now, now.monotonic_ms + 90));
        assert_eq!(
            governor.signed_storage_decision(now, 0).reason,
            Some(Reason::MemoryPressure)
        );
        assert!(governor.release_quiesced(&permit));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Network,
    Compute,
    Admission,
    Resident,
    Preflight,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Network {
    Lan,
    Wan,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum State {
    Idle,
    Ready,
    Running,
    Throttled,
    PauseRequested,
    Paused,
    ResumeRequested,
    Cancelled,
    RestartRequired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Disabled,
    ManualPause,
    Temperature,
    ThermalState,
    OnBattery,
    SensorUnavailablePower,
    BatteryFloor,
    MemoryPressure,
    MemoryWarning,
    MemoryRecovering,
    SensorUnavailableMemory,
    LowMemory,
    LowVram,
    WorkerMemoryLimit,
    LocalAi,
    DailyBudget,
    QuietHours,
    SensorUnavailableIdle,
    UserActive,
    Game,
    SensorUnavailableGame,
    Fullscreen,
    MeteredNetwork,
    TrafficCap,
    StrictOperationUnbounded,
    GpuZero,
    CpuZero,
    AdminPause,
    CoordinatorOffline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub run: bool,
    pub reason: Option<Reason>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sensors {
    pub temperature_c: Option<f64>,
    pub thermal_severe: bool,
    pub on_battery: Option<bool>,
    pub battery_pct: Option<f64>,
    pub memory_pressure: Option<MemoryPressure>,
    pub ram_available_bytes: Option<u64>,
    pub ram_observed_at: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes: Option<u64>,
    pub worker_bytes: Option<u64>,
    pub idle_s: Option<f64>,
    pub game: Option<bool>,
    pub fullscreen: bool,
    pub metered: bool,
    pub local_ai: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ledger {
    pub day: u32,
    pub wall_ms: u64,
    pub gpu_ms: u64,
    pub cpu_ms: u64,
    pub bytes: u64,
    pub lan_bytes: u64,
    pub wan_bytes: u64,
}

#[derive(Clone, Copy)]
struct Step {
    start: u64,
    end: u64,
    active: u64,
}

pub struct PermitRequest<'a> {
    pub resource: &'a str,
    pub job: &'a str,
    pub deadline_ms: u64,
    pub requirement: &'a Requirement,
    pub device: &'a DeviceSnapshot,
}

/// The host mirrors per-source cumulative usage under its existing profile
/// authority. Unknown usage is a denial, never an empty budget.
pub trait DeviceBudget: Send + Sync {
    fn wall_used(&self, ledger: &Ledger) -> Option<u64>;
    /// Called once for a newly elapsed interval, never when loading a snapshot.
    fn charge_wall(&self, ledger: &Ledger, delta: u64) -> Option<u64>;
}

pub struct Governor {
    device_budget: Option<std::sync::Arc<dyn DeviceBudget>>,
    budget_fault: bool,
    elapsed_accounted: u64,
    policy: Policy,
    ledger: Ledger,
    sensors: Sensors,
    broker: Broker,
    state: State,
    enabled: bool,
    manual_pause: bool,
    admin_pause: bool,
    online: bool,
    thermal_trip: bool,
    cool_since: Option<u64>,
    memory_recovery: bool,
    normal_since: Option<u64>,
    steps: VecDeque<Step>,
    throttle_until: u64,
}

impl Governor {
    pub fn new(policy: Policy, ledger: Ledger) -> Result<Self> {
        policy.validate()?;
        Ok(Self {
            policy,
            ledger,
            device_budget: None,
            budget_fault: false,
            elapsed_accounted: 0,
            sensors: Sensors::default(),
            broker: Broker::default(),
            state: State::Idle,
            enabled: false,
            manual_pause: false,
            admin_pause: false,
            online: true,
            thermal_trip: false,
            cool_since: None,
            memory_recovery: false,
            normal_since: None,
            steps: VecDeque::new(),
            throttle_until: 0,
        })
    }

    pub fn state(&self) -> State {
        self.state
    }
    pub fn bind_budget(&mut self, budget: std::sync::Arc<dyn DeviceBudget>) -> Result<()> {
        if self.device_budget.is_some() || budget.wall_used(&self.ledger).is_none() {
            return Err(KvalahError::new(
                ErrorCode::Unavailable,
                "device budget unavailable",
            ));
        }
        self.device_budget = Some(budget);
        Ok(())
    }

    pub fn budget_fault(&self) -> bool {
        self.budget_fault
    }

    /// Conservative telemetry for placement. A snapshot grants no authority.
    /// A failed device-accounting read yields zero remaining wall time.
    pub fn remaining_wall_ms(&self) -> u64 {
        ((self.policy().daily_hours * 3_600_000.) as u64).saturating_sub(self.effective_wall())
    }

    fn effective_wall(&self) -> u64 {
        if self.budget_fault {
            return u64::MAX;
        }
        self.device_budget
            .as_ref()
            .map_or(self.ledger.wall_ms, |device| {
                device
                    .wall_used(&self.ledger)
                    .unwrap_or(u64::MAX)
                    .max(self.ledger.wall_ms)
            })
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }
    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    pub fn set_policy(&mut self, mut next: Policy, revision: u32) -> Result<()> {
        if self.policy.revision != revision {
            return Err(KvalahError::new(
                ErrorCode::Conflict,
                "local policy changed",
            ));
        }
        next.validate()?;
        next.revision = revision
            .checked_add(1)
            .ok_or_else(|| KvalahError::new(ErrorCode::Conflict, "policy revision exhausted"))?;
        self.synchronize_policy(next)
    }

    /// Import a validated snapshot from the local policy store. Unlike editing,
    /// this never manufactures an intermediate revision or resets sensor history.
    pub fn synchronize_policy(&mut self, next: Policy) -> Result<()> {
        next.validate()?;
        if self.policy == next {
            return Ok(());
        }
        if next.revision <= self.policy.revision {
            return Err(KvalahError::new(
                ErrorCode::Conflict,
                "stale or divergent local policy",
            ));
        }
        if self.throttle_until == u64::MAX && next.gpu_target_pct > 0 {
            self.throttle_until = 0;
        }
        self.policy = next;
        self.revoke(State::ResumeRequested);
        Ok(())
    }

    pub fn enable_locally(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        self.revoke(if enabled {
            State::ResumeRequested
        } else {
            State::Idle
        });
    }

    pub fn pause_locally(&mut self, value: bool) {
        if self.manual_pause == value {
            return;
        }
        self.manual_pause = value;
        self.revoke(if value {
            State::PauseRequested
        } else {
            State::ResumeRequested
        });
    }

    pub fn pause_administratively(&mut self, value: bool) {
        self.admin_pause = value;
        self.revoke(if value {
            State::PauseRequested
        } else {
            State::ResumeRequested
        });
    }

    pub fn set_online(&mut self, online: bool) {
        if online != self.online {
            self.online = online;
            self.revoke(if online {
                State::ResumeRequested
            } else {
                State::PauseRequested
            });
        }
    }

    fn revoke(&mut self, state: State) {
        self.broker.revoke_all();
        self.state = state;
    }

    pub fn set_sensors(&mut self, sensors: Sensors) {
        let pressure = sensors.memory_pressure;
        if matches!(
            pressure,
            Some(MemoryPressure::Warning | MemoryPressure::Critical)
        ) {
            self.memory_recovery = true;
        }
        if pressure != Some(MemoryPressure::Normal) {
            self.normal_since = None;
        } else if self.memory_recovery
            && let Some(at) = sensors.ram_observed_at
        {
            if !self
                .sensors
                .ram_observed_at
                .is_some_and(|previous| at > previous && at - previous <= 10_000)
            {
                self.normal_since = None;
            }
            let start = *self.normal_since.get_or_insert(at);
            if at.saturating_sub(start) >= 10_000 {
                self.memory_recovery = false;
            }
        }
        self.sensors = sensors;
        if self
            .sensors
            .temperature_c
            .is_some_and(|temp| temp >= self.policy.temp_limit_c)
        {
            self.thermal_trip = true;
            self.cool_since = None;
        }
        if pressure == Some(MemoryPressure::Critical)
            || self.sensors.thermal_severe
            || self.thermal_trip
        {
            self.revoke(State::PauseRequested);
        }
    }

    fn advance_day(&mut self, day: u32) {
        if day > self.ledger.day {
            self.ledger = Ledger {
                day,
                ..Ledger::default()
            };
        }
    }

    pub fn account(
        &mut self,
        at: Moment,
        wall: u64,
        gpu: u64,
        cpu: u64,
        bytes: u64,
        network: Option<Network>,
    ) {
        self.advance_day(at.day);
        let day = &mut self.ledger;
        day.wall_ms = day.wall_ms.saturating_add(wall);
        day.gpu_ms = day.gpu_ms.saturating_add(gpu);
        day.cpu_ms = day.cpu_ms.saturating_add(cpu);
        day.bytes = day.bytes.saturating_add(bytes);
        match network {
            Some(Network::Lan) => day.lan_bytes = day.lan_bytes.saturating_add(bytes),
            Some(Network::Wan) => day.wan_bytes = day.wan_bytes.saturating_add(bytes),
            None => (),
        }
        self.elapsed_accounted = self.elapsed_accounted.saturating_add(wall);
        if wall != 0
            && self.device_budget.as_ref().is_some_and(|device| {
                device
                    .charge_wall(&self.ledger, wall)
                    .is_none_or(|total| total == u64::MAX)
            })
        {
            // A write failure can be ambiguous. Never replay a delta speculatively.
            self.budget_fault = true;
            self.revoke(State::RestartRequired);
        }
    }

    /// Only for a fresh one-operation Governor whose monotonic clock starts
    /// after the lease handoff. Progress intervals already debited are retained.
    pub fn settle_local_elapsed(&mut self, at: Moment) {
        let remaining = at.monotonic_ms.saturating_sub(self.elapsed_accounted);
        self.account(at, remaining, 0, 0, 0, None);
    }

    pub fn traffic_remaining(&self, network: Option<Network>) -> u64 {
        let quota = |mb: f64| (mb * 1_000_000.0).floor() as u64;
        let total = quota(self.policy.daily_traffic_mb).saturating_sub(self.ledger.bytes);
        let scoped = match network {
            Some(Network::Lan) => self
                .policy
                .lan_traffic_mb
                .map(|n| quota(n).saturating_sub(self.ledger.lan_bytes)),
            Some(Network::Wan) => self
                .policy
                .wan_traffic_mb
                .map(|n| quota(n).saturating_sub(self.ledger.wan_bytes)),
            None => None,
        };
        total.min(scoped.unwrap_or(total))
    }

    pub fn decide(
        &mut self,
        at: Moment,
        phase: Phase,
        local_action: bool,
        network: Option<Network>,
    ) -> Decision {
        self.decide_inner(at, phase, local_action, network, false)
    }
    fn decide_inner(
        &mut self,
        at: Moment,
        phase: Phase,
        local_action: bool,
        network: Option<Network>,
        interactive: bool,
    ) -> Decision {
        self.advance_day(at.day);
        self.broker.reap(at.monotonic_ms);
        let blocked = self.block_reason(at, phase, local_action, network, interactive);
        if blocked.is_some() && phase != Phase::Network {
            // A compute-only hold must not revoke independent transfer reservations.
            self.broker.revoke_compute();
            self.state = State::Paused;
        } else if phase != Phase::Network && blocked.is_none() {
            self.state = if self.broker.busy() {
                State::Running
            } else if at.monotonic_ms < self.throttle_until {
                State::Throttled
            } else {
                State::Ready
            };
        }
        Decision {
            run: blocked.is_none(),
            reason: blocked,
        }
    }

    /// Report compute admission without yielding an already-held permit.
    pub fn observe_admission(&mut self, at: Moment) -> Decision {
        self.advance_day(at.day);
        let reason = self.block_reason(at, Phase::Admission, false, None, false);
        Decision {
            run: reason.is_none(),
            reason,
        }
    }

    /// Admission and liveness for remotely assigned, CPU-only transfers.
    pub fn transfer_decision(&mut self, at: Moment, buffer_bytes: u64) -> Decision {
        self.transfer_with_ram(
            at,
            false,
            self.policy.ram_reserve_bytes().saturating_add(buffer_bytes),
        )
    }

    pub fn signed_storage_decision(&mut self, at: Moment, extra_bytes: u64) -> Decision {
        self.transfer_with_ram(
            at,
            false,
            self.policy
                .storage_reserve_bytes()
                .saturating_add(extra_bytes),
        )
    }

    /// The lab entry point has already authenticated the local profile.
    /// Normal background and remotely assigned transfers cannot use this path.
    pub fn local_lab_transfer_decision(&mut self, at: Moment, extra_bytes: u64) -> Decision {
        self.transfer_with_ram(
            at,
            true,
            self.policy
                .storage_reserve_bytes()
                .saturating_add(extra_bytes),
        )
    }

    fn transfer_with_ram(&mut self, at: Moment, local: bool, required: u64) -> Decision {
        let gate = self.decide(at, Phase::Network, local, Some(Network::Lan));
        let reason = gate.reason.or_else(|| {
            if self.admin_pause {
                Some(Reason::AdminPause)
            } else if !self.online {
                Some(Reason::CoordinatorOffline)
            } else if self.policy.strict_activity {
                Some(Reason::StrictOperationUnbounded)
            } else {
                self.ram_floor(at, required)
            }
        });
        Decision {
            run: reason.is_none(),
            reason,
        }
    }

    fn ram_floor(&self, at: Moment, required: u64) -> Option<Reason> {
        if required == 0 {
            return None;
        }
        match self.fresh_ram(at) {
            None => Some(Reason::SensorUnavailableMemory),
            Some(free) if free < required => Some(Reason::LowMemory),
            _ => None,
        }
    }

    fn fresh_ram(&self, at: Moment) -> Option<u64> {
        self.sensors
            .ram_available_bytes
            .zip(self.sensors.ram_observed_at)
            .filter(|(_, t)| at.wall_ms.checked_sub(*t).is_some_and(|age| age <= 20_000))
            .map(|(bytes, _)| bytes)
    }

    /// Advisory upper bound for a metadata claim. Admission of each actual
    /// part and ongoing resource ownership are checked independently.
    pub fn transfer_buffer_limit(&self, at: Moment) -> u64 {
        self.fresh_ram(at)
            .unwrap_or_default()
            .saturating_sub(self.policy.storage_reserve_bytes())
    }

    fn block_reason(
        &mut self,
        at: Moment,
        phase: Phase,
        local: bool,
        network: Option<Network>,
        interactive: bool,
    ) -> Option<Reason> {
        use Reason::*;
        let p = &self.policy;
        let s = &self.sensors;
        if at.minute >= 1440 {
            return Some(QuietHours);
        }
        let online_compute = phase != Phase::Network;
        if !self.enabled && !local {
            return Some(Disabled);
        }
        if self.manual_pause {
            return Some(ManualPause);
        }
        if let Some(temp) = s.temperature_c.filter(|n| n.is_finite()) {
            if temp >= p.temp_limit_c {
                self.thermal_trip = true;
                self.cool_since = None;
            } else if self.thermal_trip && temp <= p.temp_limit_c - p.temp_hysteresis_c {
                let started = *self.cool_since.get_or_insert(at.monotonic_ms);
                if at.monotonic_ms.saturating_sub(started) >= 30_000 {
                    self.thermal_trip = false;
                }
            } else {
                self.cool_since = None;
            }
        }
        if self.thermal_trip {
            return Some(Temperature);
        }
        if s.thermal_severe {
            return Some(ThermalState);
        }
        if p.only_ac {
            match s.on_battery {
                Some(true) => return Some(OnBattery),
                None => return Some(SensorUnavailablePower),
                Some(false) => (),
            }
        } else if p.battery_floor_pct > 0.0 && s.on_battery != Some(false) {
            match s.battery_pct.filter(|n| (0.0..=100.0).contains(n)) {
                Some(level) if level < p.battery_floor_pct => return Some(BatteryFloor),
                Some(_) if s.on_battery == Some(true) => (),
                _ => return Some(SensorUnavailablePower),
            }
        }
        if s.memory_pressure == Some(kvalah_scheduler::MemoryPressure::Critical) {
            return Some(MemoryPressure);
        }
        if online_compute && s.memory_pressure == Some(kvalah_scheduler::MemoryPressure::Warning) {
            return Some(MemoryWarning);
        }
        if online_compute && self.memory_recovery {
            return Some(MemoryRecovering);
        }
        if matches!(phase, Phase::Admission | Phase::Resident | Phase::Preflight) {
            if let Some(reason) = self.ram_floor(at, p.ram_reserve_bytes()) {
                return Some(reason);
            }
            if s.vram_total_bytes
                .zip(s.vram_used_bytes)
                .is_some_and(|(total, used)| {
                    (total.saturating_sub(used) as f64) < p.min_free_vram_gib * GIB as f64
                })
            {
                return Some(LowVram);
            }
        }
        if p.max_worker_mem_gib
            .zip(s.worker_bytes)
            .is_some_and(|(limit, bytes)| bytes as f64 > limit * GIB as f64)
        {
            return Some(WorkerMemoryLimit);
        }
        if self.admin_pause && online_compute {
            return Some(AdminPause);
        }
        if !self.online && online_compute && !local {
            return Some(CoordinatorOffline);
        }
        if p.pause_on_local_ai && s.local_ai {
            return Some(LocalAi);
        }
        if self.effective_wall() as f64 >= p.daily_hours * 3_600_000.0 {
            return Some(DailyBudget);
        }
        if p.quiet_hours.is_some_and(|(a, b)| {
            if a <= b {
                (a..b).contains(&at.minute)
            } else {
                at.minute >= a || at.minute < b
            }
        }) {
            return Some(QuietHours);
        }
        if p.only_idle && !interactive {
            let Some(idle) = s.idle_s.filter(|n| n.is_finite()) else {
                return Some(SensorUnavailableIdle);
            };
            if idle < p.idle_minutes * 60.0 {
                return Some(UserActive);
            }
        }
        if p.pause_on_games {
            match s.game {
                Some(true) => return Some(Game),
                None => return Some(SensorUnavailableGame),
                Some(false) => (),
            }
        }
        if p.pause_on_fullscreen && s.fullscreen {
            return Some(Fullscreen);
        }
        if phase == Phase::Network {
            if !p.allow_metered && s.metered {
                return Some(MeteredNetwork);
            }
            if self.traffic_remaining(network) == 0 {
                return Some(TrafficCap);
            }
        } else if p.strict_activity {
            return Some(StrictOperationUnbounded);
        }
        if online_compute && p.gpu_target_pct == 0 {
            return Some(GpuZero);
        }
        if p.cpu_target_pct == 0 {
            return Some(CpuZero);
        }
        None
    }

    pub fn reserve(&mut self, request: PermitRequest<'_>, at: Moment) -> Result<Permit> {
        let gate = self.decide(at, Phase::Admission, false, None);
        if !gate.run || at.monotonic_ms < self.throttle_until {
            return Err(KvalahError::new(
                ErrorCode::Paused,
                "local policy is pausing compute",
            ));
        }
        admit(request.requirement, request.device, at.wall_ms).map_err(|_| {
            KvalahError::new(ErrorCode::ForbiddenScope, "workload admission refused")
        })?;
        let permit = self.broker.reserve(
            request.resource,
            request.job,
            request.requirement.workload,
            at.monotonic_ms,
            request.deadline_ms,
        )?;
        self.state = State::Running;
        Ok(permit)
    }

    pub fn active(&mut self, permit: &Permit, at: Moment) -> bool {
        self.decide(at, Phase::Admission, false, None).run
            && self.broker.active(permit, at.monotonic_ms)
    }

    pub fn release(&mut self, permit: &Permit) -> bool {
        self.broker.release(permit)
    }

    pub fn reserve_resources(
        &mut self,
        request: PermitRequest<'_>,
        demand: Demand,
        capacity: Resources,
        at: Moment,
    ) -> Result<ResourcePermit> {
        let scope = ResourceScope::General(request.requirement.workload);
        self.reserve_scoped(request, demand, capacity, at, scope)
    }

    pub fn reserve_signed_storage(
        &mut self,
        request: PermitRequest<'_>,
        demand: Demand,
        capacity: Resources,
        at: Moment,
    ) -> Result<ResourcePermit> {
        if request.requirement.workload != Workload::ModelTransfer || demand.resources.transfers > 1
        {
            return Err(KvalahError::new(
                ErrorCode::InvalidSchema,
                "invalid signed Storage permit",
            ));
        }
        self.reserve_scoped(request, demand, capacity, at, ResourceScope::SignedStorage)
    }

    fn reserve_scoped(
        &mut self,
        request: PermitRequest<'_>,
        demand: Demand,
        mut capacity: Resources,
        at: Moment,
        scope: ResourceScope,
    ) -> Result<ResourcePermit> {
        if request.requirement.workload == Workload::ModelTransfer {
            if demand.resources.gpu_slots != 0
                || demand.resources.vram_bytes != 0
                || demand.resources.unified_bytes != 0
                || demand.resident_model.is_some()
                || request.requirement.runtime.is_some()
                || request.requirement.model.is_some()
                || request.requirement.calibration.is_some()
                || request.requirement.vram_bytes != 0
            {
                return Err(KvalahError::new(
                    ErrorCode::InvalidSchema,
                    "transfer permit cannot authorize GPU work",
                ));
            }
            let gate = match scope {
                ResourceScope::SignedStorage => {
                    self.signed_storage_decision(at, demand.resources.ram_bytes)
                }
                ResourceScope::General(_) => self.transfer_decision(at, demand.resources.ram_bytes),
            };
            if let Some(reason) = gate.reason {
                return Err(KvalahError::new(
                    if reason == Reason::TrafficCap {
                        ErrorCode::TrafficCap
                    } else {
                        ErrorCode::Paused
                    },
                    format!("transfer admission: {reason:?}"),
                ));
            }
        } else if !self.decide(at, Phase::Admission, false, None).run
            || at.monotonic_ms < self.throttle_until
        {
            return Err(KvalahError::new(
                ErrorCode::Paused,
                "local policy is pausing compute",
            ));
        }
        admit(request.requirement, request.device, at.wall_ms).map_err(|_| {
            KvalahError::new(ErrorCode::ForbiddenScope, "workload admission refused")
        })?;
        if let Some(cap) = self.policy.max_worker_mem_gib {
            // The broker sums ordinary and unified reservations into this
            // host-memory capacity. Discrete VRAM has its own dimension.
            capacity.ram_bytes = capacity.ram_bytes.min((cap * GIB as f64) as u64);
        }
        self.broker.reserve_resources(
            request.job,
            scope,
            demand,
            capacity,
            at.monotonic_ms,
            request.deadline_ms,
        )
    }

    pub fn resources_held(&self) -> bool {
        self.broker.busy()
    }

    /// Called by a local interactive dispatcher. Busy reservations are kept
    /// until their runtime has acknowledged release of the underlying resource.
    pub fn request_yield(&mut self, priority: u8) -> usize {
        self.broker.request_yield(priority)
    }

    pub fn resource_active(&mut self, permit: &ResourcePermit, at: Moment) -> bool {
        if !self.broker.resource_active(permit, at.monotonic_ms) {
            return false;
        }
        if permit.signed_storage {
            // A live owner already reserved its working allowance. Every new
            // part checks its full allowance just before starting I/O.
            self.signed_storage_decision(at, 0).run
        } else if permit.workload == Workload::ModelTransfer {
            let buffer = self
                .broker
                .demand(permit)
                .expect("active reservation")
                .resources
                .ram_bytes;
            self.transfer_decision(at, buffer).run
        } else if permit.workload == Workload::RuntimeProbe {
            self.decide(at, Phase::Admission, false, None).run
        } else {
            self.decide(at, Phase::Compute, false, None).run
        }
    }

    pub fn renew_resources(&mut self, permit: &ResourcePermit, at: Moment, deadline: u64) -> bool {
        (permit.workload != Workload::ModelTransfer || self.resource_active(permit, at))
            && self
                .broker
                .renew_resources(permit, at.monotonic_ms, deadline)
    }

    pub fn resident_model(&self, permit: &ResourcePermit) -> Option<kvalah_core::Sha256Digest> {
        self.broker.resident_model(permit)
    }

    /// Release only after joining the execution owner and releasing its residency.
    pub fn release_quiesced(&mut self, permit: &ResourcePermit) -> bool {
        self.broker.release_quiesced(permit)
    }

    pub fn cancel(&mut self, permit: &Permit) -> bool {
        if self.broker.cancel(permit) {
            self.state = State::Cancelled;
            true
        } else {
            false
        }
    }

    pub fn after_step(&mut self, active_ms: u64, started_ms: u64, at: Moment) -> Result<f64> {
        self.after_step_with_cap(active_ms, started_ms, at, self.policy.gpu_target_pct)
    }

    /// A per-step resource observation may only narrow the configured duty cycle.
    pub fn after_step_with_cap(
        &mut self,
        active_ms: u64,
        started_ms: u64,
        at: Moment,
        observed_cap_pct: u8,
    ) -> Result<f64> {
        let cap = self.policy.gpu_target_pct.min(observed_cap_pct);
        let end = at.monotonic_ms;
        if active_ms > end.saturating_sub(started_ms)
            || end < started_ms
            || self.steps.back().is_some_and(|step| started_ms < step.end)
        {
            self.revoke(State::RestartRequired);
            return Err(KvalahError::new(
                ErrorCode::InvalidSchema,
                "invalid monotonic compute sample",
            ));
        }
        self.steps
            .retain(|step| step.end >= end.saturating_sub(300_000));
        if self.steps.len() >= 60_000 {
            self.revoke(State::RestartRequired);
            return Err(KvalahError::new(
                ErrorCode::RateLimited,
                "compute sample capacity reached",
            ));
        }
        self.steps.push_back(Step {
            start: started_ms,
            end,
            active: active_ms,
        });
        let f = f64::from(cap) / 100.0;
        if f == 0.0 {
            self.throttle_until = u64::MAX;
            self.revoke(State::Throttled);
            return Ok(f64::INFINITY);
        }
        if f == 1.0 {
            self.throttle_until = end;
            return Ok(0.0);
        }
        let from = end.saturating_sub(60_000);
        let (active, first) = self
            .steps
            .iter()
            .filter(|s| s.end >= from)
            .fold((0_u64, end), |(active, first), s| {
                (active.saturating_add(s.active), first.min(s.start))
            });
        let base = active_ms as f64 * (1.0 - f) / f;
        let correction = active as f64 / f - end.saturating_sub(first.max(from)) as f64;
        let rest = base.max(correction).min(base * 3.0 + 1000.0).max(0.0);
        self.throttle_until = end.saturating_add(rest.ceil() as u64);
        self.state = if rest > 0.0 {
            State::Throttled
        } else {
            State::Running
        };
        Ok(rest)
    }
}

#[test]
fn snapshot_gap_is_not_an_edit_and_cannot_roll_back() {
    for gap in [0, 1, 2, 3, 8, 64, 1_000_000] {
        let initial = Policy::default();
        let mut observer = Governor::new(initial.clone(), Ledger::default()).unwrap();
        let mut latest = initial.clone();
        latest.revision += gap;
        observer.synchronize_policy(latest.clone()).unwrap();
        assert_eq!(observer.policy(), &latest);
        observer.synchronize_policy(latest.clone()).unwrap();
        let mut forged = latest.clone();
        forged.only_idle = !latest.only_idle;
        assert!(observer.synchronize_policy(forged).is_err());
        if gap > 0 {
            assert!(observer.synchronize_policy(initial.clone()).is_err());
            assert!(
                observer
                    .set_policy(initial.clone(), initial.revision)
                    .is_err()
            );
        }
        assert_eq!(observer.policy(), &latest);
        observer.set_policy(initial, latest.revision).unwrap();
        assert_eq!(observer.policy().revision, latest.revision + 1);
    }
}
