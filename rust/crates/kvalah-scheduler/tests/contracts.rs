use kvalah_core::{DeviceId, ErrorCode, RuntimeFingerprint, TrainCursor};
use kvalah_protocol::{dto::Backend, hash::sha256};
use kvalah_scheduler::*;
use proptest::prelude::*;

fn worker(index: u8) -> DeviceId {
    format!("dev-{index:032x}").parse().unwrap()
}

fn round() -> RoundContract {
    RoundContract {
        id: "hetero-synthetic".parse().unwrap(),
        parent: sha256(b"synthetic parent"),
        dataset_id: "synthetic@1".into(),
        dataset_sha256: sha256(b"synthetic dataset"),
        context: 256,
        cursor: TrainCursor {
            epoch: 0.try_into().unwrap(),
            index: 4.try_into().unwrap(),
        },
        next_cursor: TrainCursor {
            epoch: 0.try_into().unwrap(),
            index: 12.try_into().unwrap(),
        },
        quorum: Quorum {
            mode: QuorumMode::All,
            min: 2,
            target: 2,
            min_tokens: 712.try_into().unwrap(),
        },
        slots: [(0_u16, 425_u64, 4_u64), (1, 287, 8)]
            .into_iter()
            .map(|(slot, tokens, start)| Slot {
                worker: Some(worker(slot as u8 + 1)),
                slot,
                tokens: tokens.try_into().unwrap(),
                steps: 4,
                shard: sha256(&slot.to_be_bytes()),
                mask_checksum: sha256(&tokens.to_be_bytes()),
                row_ids: (start..start + 4).map(|n| format!("train-{n}")).collect(),
                train_indices: (start..start + 4).map(|n| n.try_into().unwrap()).collect(),
            })
            .collect(),
    }
}

#[test]
fn hetero_slot_binding_is_confirmed_and_quorum_counts_distinct_devices() {
    let contract = round();
    let preview = contract.clone().preview().unwrap();
    let mut reversed = contract.clone();
    reversed.slots.reverse();
    assert_eq!(
        preview.digest(),
        reversed.confirm(preview.digest()).unwrap().digest()
    );
    assert_eq!(
        preview.select_slot([1, 0], &worker(1), Some(false)),
        Some(0)
    );
    assert_eq!(preview.select_slot([0, 1], &worker(2), Some(true)), Some(1));
    assert_eq!(preview.select_slot([0, 1], &worker(3), None), None);
    assert!(!preview.sealable([(0, &worker(1))], 200, 100, 150));
    assert!(!preview.sealable([(0, &worker(1)), (1, &worker(1))], 200, 100, 150));
    assert!(!preview.sealable([(1, &worker(1)), (0, &worker(2))], 200, 100, 150));
    assert!(preview.sealable([(1, &worker(2)), (0, &worker(1))], 120, 100, 150));
    let mut duplicate = contract.clone();
    duplicate.slots[0].worker = Some(worker(2));
    assert_eq!(
        duplicate.preview().unwrap_err().code,
        ErrorCode::InvalidSchema
    );
    let mut changed = contract;
    changed.slots[0].worker = Some(worker(3));
    assert_eq!(
        changed.confirm(preview.digest()).unwrap_err().code,
        ErrorCode::Stale
    );
}

fn demand(backend: Backend, workload: Workload) -> (Requirement, DeviceSnapshot) {
    let fingerprint = RuntimeFingerprint(sha256(b"test runtime"));
    let digest = sha256(b"test model");
    (
        Requirement {
            workload,
            backend: backend.clone(),
            runtime: Some(fingerprint),
            model: Some(digest),
            context: 256,
            ram_bytes: 200,
            vram_bytes: 240,
            disk_bytes: 300,
            traffic_bytes: 500,
            calibration: None,
        },
        DeviceSnapshot {
            approved: true,
            drained: false,
            consent: true,
            allowed_workloads: vec![workload],
            heartbeat_at: Some(95_000),
            transport_age_ms: Some(2000),
            backend: Some(backend),
            runtime: Some(fingerprint),
            runtime_observed_at: Some(98_000),
            model: Some(digest),
            calibration_key: None,
            preflight_ok: true,
            preflight_context: Some(256),
            ram_sample_age_ms: Some(200),
            gpu_sample_age_ms: Some(100),
            ram_available: Some(800),
            ram_reserve: Some(400),
            vram_free: Some(440),
            vram_reserve: Some(200),
            worker_limit: Some(300),
            memory_pressure: MemoryPressure::Normal,
            temperature_c: Some(78.0),
            temperature_limit_c: Some(80.0),
            disk_available: Some(1000),
            traffic_remaining: Some(500),
            cpu_budget_pct: Some(25),
            gpu_duty_pct: Some(10),
            governor_allowed: true,
            busy: false,
        },
    )
}

#[test]
fn admission_keeps_sensor_policy_and_runtime_failures_distinct() {
    use Admission::*;
    for (backend, mode) in [
        (Backend::Cuda, Workload::Training),
        (Backend::Mlx, Workload::Evaluation),
        (Backend::TorchCpuTest, Workload::Inference),
        (Backend::Mock, Workload::Offload),
    ] {
        let (req, view) = demand(backend, mode);
        assert_eq!(admit(&req, &view, 100_000), Ok(()));
        let mut changed = view.clone();
        changed.allowed_workloads.clear();
        assert_eq!(admit(&req, &changed, 100_000), Err(ForbiddenScope));
        let mut changed = view.clone();
        changed.runtime = Some(RuntimeFingerprint(sha256(b"wrong runtime")));
        assert_eq!(admit(&req, &changed, 100_000), Err(RuntimeMismatch));
        assert_eq!(admit(&req, &view, 125_000), Err(HeartbeatExpired));
        let mut changed = view.clone();
        changed.ram_sample_age_ms = None;
        assert_eq!(admit(&req, &changed, 100_000), Err(TelemetryStale));
        let mut changed = view;
        changed.cpu_budget_pct = None;
        assert_eq!(admit(&req, &changed, 100_000), Err(ResourcePolicyBlocked));
    }

    let (cuda, mut sensor) = demand(Backend::Cuda, Workload::Training);
    sensor.vram_free = Some(439);
    assert_eq!(admit(&cuda, &sensor, 100_000), Err(InsufficientVram));
    sensor.temperature_c = None;
    assert_eq!(admit(&cuda, &sensor, 100_000), Err(TemperatureUnavailable));
    sensor.temperature_c = Some(80.0);
    assert_eq!(admit(&cuda, &sensor, 100_000), Err(ThermalLimit));

    let (mut mlx, mut sensor) = demand(Backend::Mlx, Workload::Evaluation);
    sensor.memory_pressure = MemoryPressure::Warning;
    assert_eq!(
        admit(&mlx, &sensor, 100_000),
        Err(BlockedInsufficientUnifiedMemory)
    );
    sensor.memory_pressure = MemoryPressure::Unknown;
    assert_eq!(admit(&mlx, &sensor, 100_000), Err(MemoryTelemetry));
    sensor.memory_pressure = MemoryPressure::Normal;
    let key = sha256(b"approved");
    mlx.calibration = Some(Calibration {
        profile_key: key,
        runtime: mlx.runtime.unwrap(),
        valid_until: 110_000,
        required_bytes: 201,
    });
    assert_eq!(admit(&mlx, &sensor, 100_000), Err(InvalidCalibration));
    sensor.calibration_key = Some(key);
    assert_eq!(admit(&mlx, &sensor, 100_000), Ok(()));
    assert_eq!(admit(&mlx, &sensor, 110_000), Err(InvalidCalibration));
}

fn candidate(index: u8) -> Candidate {
    Candidate {
        device: worker(index),
        group: "lab".into(),
        runtime: "mock".into(),
        remaining_traffic: 100_000,
        free_disk: 100_000,
        cached: Default::default(),
        resident: None,
        tokens_per_s: 40.0,
        duty_pct: 10,
        bytes_per_s: 100_000.0,
        rtt_ms: 3.0,
        cold_start_s: 0.0,
        recent_failures: 0,
    }
}
fn job(id: &str, priority: i32) -> PlacementJob {
    PlacementJob {
        id: id.into(),
        priority,
        enqueued_at: 500_000,
        device: None,
        excluded: Default::default(),
        group: Some("lab".into()),
        runtimes: vec!["mock".into()],
        backbone: None,
        tokens: 400,
        artifacts: vec![],
    }
}

#[test]
fn placement_priority_aging_exclusions_and_reservations() {
    let mut waited = job("waited", 0);
    waited.enqueued_at = 10;
    waited.excluded.insert(worker(1));
    let mut mandated = job("named", 1);
    mandated.device = Some(worker(1));
    let placed = schedule(&[mandated, waited], &[candidate(1), candidate(2)], 500_000);
    assert_eq!(
        placed
            .iter()
            .map(|p| (p.task.as_str(), p.device.clone()))
            .collect::<Vec<_>>(),
        [("waited", worker(2)), ("named", worker(1))]
    );
    assert!(schedule(&[job("x", 2)], &[candidate(1), candidate(1)], 500_000).is_empty());
}

proptest! {
    #[test]
    fn authenticated_device_order_does_not_change_placement(offset in 0_usize..16, reversed in any::<bool>()) {
        let jobs=(0..16).map(|j|job(&format!("job-{j:02}"),1)).collect::<Vec<_>>();
        let reference=(0..16).map(candidate).collect::<Vec<_>>();
        let mut permuted=reference.clone();
        permuted.rotate_left(offset);
        if reversed {permuted.reverse();}
        prop_assert_eq!(schedule(&jobs,&reference,500_000),schedule(&jobs,&permuted,500_000));
    }
}
