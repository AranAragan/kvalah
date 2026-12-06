use kvalah_core::ErrorCode;
use kvalah_governor::*;
use kvalah_scheduler::MemoryPressure;

fn time(delta: u64) -> Moment {
    Moment {
        wall_ms: 2_000_000 + delta,
        monotonic_ms: delta,
        day: 100,
        minute: 620,
    }
}
fn sensors(delta: u64) -> Sensors {
    Sensors {
        on_battery: Some(false),
        idle_s: Some(900.0),
        game: Some(false),
        ram_available_bytes: Some(8 << 30),
        ram_observed_at: Some(time(delta).wall_ms),
        memory_pressure: Some(MemoryPressure::Normal),
        ..Sensors::default()
    }
}

#[test]
fn local_pause_outlasts_admin_and_reconnect() {
    let mut g = Governor::new(Policy::default(), Ledger::default()).unwrap();
    assert_eq!(
        g.decide(time(1), Phase::Admission, false, None).reason,
        Some(Reason::Disabled)
    );
    g.enable_locally(true);
    assert_eq!(
        g.decide(time(2), Phase::Admission, false, None).reason,
        Some(Reason::SensorUnavailablePower)
    );
    g.set_sensors(sensors(3));
    assert!(g.decide(time(3), Phase::Admission, false, None).run);
    g.pause_locally(true);
    g.pause_administratively(true);
    g.set_online(false);
    assert_eq!(
        g.decide(time(4), Phase::Admission, false, None).reason,
        Some(Reason::ManualPause)
    );
    g.pause_administratively(false);
    g.set_online(true);
    assert_eq!(
        g.decide(time(5), Phase::Admission, true, None).reason,
        Some(Reason::ManualPause)
    );
    g.pause_locally(false);
    g.set_online(false);
    assert_eq!(
        g.decide(time(6), Phase::Admission, false, None).reason,
        Some(Reason::CoordinatorOffline)
    );
    assert!(g.decide(time(6), Phase::Network, false, None).run);
    g.set_online(true);
    assert_eq!(
        g.decide(time(20_004), Phase::Admission, false, None).reason,
        Some(Reason::SensorUnavailableMemory)
    );
}

#[test]
fn pressure_and_temperature_need_sustained_recovery() {
    let mut g = Governor::new(Policy::default(), Ledger::default()).unwrap();
    g.enable_locally(true);
    g.set_sensors(Sensors {
        memory_pressure: Some(MemoryPressure::Warning),
        ..sensors(1)
    });
    assert_eq!(
        g.decide(time(1), Phase::Compute, false, None).reason,
        Some(Reason::MemoryWarning)
    );
    assert!(g.decide(time(1), Phase::Network, false, None).run);
    g.set_sensors(Sensors {
        memory_pressure: Some(MemoryPressure::Critical),
        ..sensors(2)
    });
    assert_eq!(
        g.decide(time(2), Phase::Network, false, None).reason,
        Some(Reason::MemoryPressure)
    );
    g.set_sensors(sensors(3));
    assert_eq!(
        g.decide(time(3), Phase::Compute, false, None).reason,
        Some(Reason::MemoryRecovering)
    );
    g.set_sensors(sensors(7_003));
    g.set_sensors(sensors(10_003));
    assert!(g.decide(time(10_003), Phase::Compute, false, None).run);
    g.set_sensors(Sensors {
        temperature_c: Some(85.0),
        ..sensors(11_000)
    });
    g.set_sensors(Sensors {
        temperature_c: Some(73.0),
        ..sensors(12_000)
    });
    assert_eq!(
        g.decide(time(12_000), Phase::Compute, false, None).reason,
        Some(Reason::Temperature)
    );
    assert_eq!(
        g.decide(time(41_999), Phase::Compute, false, None).reason,
        Some(Reason::Temperature)
    );
    assert!(g.decide(time(42_000), Phase::Compute, false, None).run);
}

#[test]
fn budgets_survive_reopen_and_duty_is_measured() {
    let p = Policy {
        daily_hours: 1.0,
        ..Policy::default()
    };
    let mut g = Governor::new(p.clone(), Ledger::default()).unwrap();
    g.account(time(3), 3_600_000, 2000, 1500, 10, Some(Network::Lan));
    let mut reopened = Governor::new(
        p,
        serde_json::from_str(&serde_json::to_string(g.ledger()).unwrap()).unwrap(),
    )
    .unwrap();
    reopened.enable_locally(true);
    reopened.set_sensors(sensors(5));
    let back = Moment { day: 99, ..time(5) };
    assert_eq!(
        reopened.decide(back, Phase::Compute, false, None).reason,
        Some(Reason::DailyBudget)
    );
    let following = Moment {
        day: 101,
        ..time(6)
    };
    assert!(reopened.decide(following, Phase::Compute, false, None).run);
    assert_eq!(reopened.after_step(100, 0, time(100)).unwrap(), 900.0);
    let stale = reopened.after_step(100, 50, time(150)).unwrap_err();
    assert_eq!(stale.code, ErrorCode::InvalidSchema);
    assert_eq!(reopened.state(), State::RestartRequired);
}
