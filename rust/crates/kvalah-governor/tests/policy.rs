use kvalah_core::ErrorCode;
use kvalah_governor::*;
use kvalah_scheduler::MemoryPressure;
use kvalah_scheduler::{DeviceSnapshot, Requirement, Workload};
use serde_json::json;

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
fn extended_budget_still_honors_thermal_memory_activity_and_prior_usage() {
    let policy = Policy {
        daily_hours: 24.,
        extended_hours: true,
        profile: Profile::Full,
        cpu_target_pct: 25,
        gpu_target_pct: 25,
        ..Default::default()
    };
    let mut g = Governor::new(policy, Ledger::default()).unwrap();
    g.set_sensors(sensors(1));
    g.account(time(1), 14_400_000, 0, 0, 0, None);
    assert_eq!(g.remaining_wall_ms(), 72_000_000);
    for phase in [Phase::Preflight, Phase::Compute] {
        g.set_sensors(Sensors {
            thermal_severe: true,
            ..sensors(2)
        });
        assert_eq!(
            g.decide(time(2), phase, true, None).reason,
            Some(Reason::ThermalState)
        );
        g.set_sensors(Sensors {
            idle_s: Some(1.),
            ..sensors(3)
        });
        assert_eq!(
            g.decide(time(3), phase, true, None).reason,
            Some(Reason::UserActive)
        );
    }
    g.set_sensors(Sensors {
        ram_available_bytes: Some(1 << 30),
        ..sensors(4)
    });
    assert_eq!(
        g.decide(time(4), Phase::Preflight, true, None).reason,
        Some(Reason::LowMemory)
    );
    g.set_sensors(sensors(5));
    assert!(g.decide(time(5), Phase::Preflight, true, None).run);
    g.set_sensors(Sensors {
        temperature_c: Some(80.),
        ..sensors(6)
    });
    assert_eq!(
        g.decide(time(6), Phase::Compute, true, None).reason,
        Some(Reason::Temperature)
    );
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

#[test]
fn policy_caps_the_sum_of_mlx_and_storage_reservations() {
    const GIB: u64 = 1 << 30;
    const BUFFER: u64 = 9 << 20;
    for storage_first in [false, true] {
        for under in [0, BUFFER, BUFFER + 1] {
            let at = time(100);
            let mut g = Governor::new(
                Policy {
                    max_worker_mem_gib: Some(6.0),
                    ..Policy::default()
                },
                Ledger::default(),
            )
            .unwrap();
            g.enable_locally(true);
            g.set_sensors(Sensors {
                ram_available_bytes: Some(20 * GIB),
                ..sensors(100)
            });
            let cap = Resources {
                ram_bytes: 18 * GIB,
                unified_bytes: 18 * GIB,
                gpu_slots: 1,
                transfers: 1,
                ..Resources::default()
            };
            let reserve = |g: &mut Governor, storage: bool| {
                let (job, workload, backend, ram) = if storage {
                    ("storage", Workload::ModelTransfer, "mock", BUFFER)
                } else {
                    ("evaluation", Workload::Evaluation, "mlx", 6 * GIB - under)
                };
                let req = Requirement {
                    workload,
                    backend: serde_json::from_value(json!(backend)).unwrap(),
                    runtime: None,
                    model: None,
                    context: 256,
                    ram_bytes: ram,
                    vram_bytes: 0,
                    disk_bytes: 0,
                    traffic_bytes: 0,
                    calibration: None,
                };
                let d: DeviceSnapshot = serde_json::from_value(json!({"approved":true,"drained":false,"consent":true,
                    "allowed_workloads":[workload],"heartbeat_at":at.wall_ms,"backend":backend,"transport_age_ms":0,
                    "preflight_ok":true,"preflight_context":256,"ram_sample_age_ms":0,"ram_available":20*GIB,
                    "ram_reserve":2*GIB,"worker_limit":6*GIB,"memory_pressure":"normal","disk_available":1,
                    "traffic_remaining":1,"cpu_budget_pct":10,"gpu_duty_pct":10,"governor_allowed":true,"busy":false})).unwrap();
                let request = PermitRequest {
                    resource: "shared",
                    job,
                    requirement: &req,
                    device: &d,
                    deadline_ms: 1_000,
                };
                let demand = Demand {
                    resources: if storage {
                        Resources {
                            ram_bytes: ram,
                            ..Resources::default()
                        }
                    } else {
                        Resources {
                            unified_bytes: ram,
                            gpu_slots: 1,
                            ..Resources::default()
                        }
                    },
                    priority: 0,
                    preemptible: true,
                    resident_model: None,
                };
                g.reserve_resources(request, demand, cap, at)
            };
            let first = reserve(&mut g, storage_first).unwrap();
            let second = reserve(&mut g, !storage_first);
            assert_eq!(second.is_ok(), under >= BUFFER);
            assert!(g.resource_active(&first, at));
            assert!(g.release_quiesced(&first));
            if let Ok(second) = second {
                assert!(g.resource_active(&second, at));
                assert!(g.release_quiesced(&second));
            }
            assert!(reserve(&mut g, !storage_first).is_ok());
        }
    }
}
