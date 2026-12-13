use kvalah_inference::placement::*;
fn inventory(n: usize) -> (Model, Vec<Device>) {
    let m = Model {
        architecture: "synthetic".into(),
        quantization: "f32".into(),
        model: [17; 32],
        layers: n,
        tensors: (0..n)
            .map(|i| Tensor {
                name: format!("layer.{i}"),
                layer: i,
                bytes: 100,
                digest: [i as u8 + 1; 32],
            })
            .collect(),
        total_bytes: n as u64 * 100,
        context: 10,
        batch: 1,
        kv_bytes_per_layer_token: 1,
        activation_bytes_per_token: 5,
        temporary_bytes: 10,
    };
    let d = Device {
        pool: [1; 32],
        runtime: [7; 32],
        backend: Backend::Cpu,
        compatibility: [8; 32],
        architecture: m.architecture.clone(),
        quantization: m.quantization.clone(),
        online: true,
        total: 2000,
        available: 500,
        reserve: 30,
        overhead: 5,
        fragmentation: 5,
        layer_us: 10,
        incoming_bytes_s: 0,
        latency_us: 0,
    };
    let peer = Device {
        pool: [2; 32],
        incoming_bytes_s: 1_000_000,
        latency_us: 5,
        ..d.clone()
    };
    (m, vec![d, peer])
}
#[test]
fn checked_memory_includes_the_full_kv_reservation_and_rejects_stale_plans() {
    let (mut m, mut d) = inventory(8);
    let p = plan(&m, &d).unwrap();
    assert_eq!(p.stages[0].end_exclusive, 4);
    assert_eq!(p.stages[1].tensors, [4, 5, 6, 7]);
    assert_eq!(p.stages[0].required, 500);
    assert_eq!(p.stages[1].transfer_us, 10);
    assert_eq!(p.first_step_us, 90);
    assert_eq!(p.pipeline_period_us, 50);
    p.revalidate(&m, &d).unwrap();
    println!("PLAN {}", serde_json::to_string(&p).unwrap());
    d[1].available -= 1;
    assert_eq!(plan(&m, &d), Err(Refusal::Capacity));
    d[1].available += 1;
    d[1].runtime = [9; 32];
    assert_eq!(p.revalidate(&m, &d), Err(Refusal::Stale));
    m.context += 1;
    assert_eq!(plan(&m, &d), Err(Refusal::Capacity));
}
#[test]
fn partition_agrees_with_an_independent_exhaustive_two_stage_search() {
    let mut cases = 0;
    for layers in 2..=16 {
        for free in [220, 390, 500, 800, 1000, 1800] {
            for latency in [0, 8, 35] {
                let (m, mut d) = inventory(layers);
                d[0].available = free;
                d[1].available = 1100;
                d[1].latency_us = latency;
                d[1].layer_us = 17;
                let oracle = (1..layers as u64)
                    .filter(|&i| 60 + 110 * i <= free && 60 + 110 * (layers as u64 - i) <= 1100)
                    .map(|i| (10 * i).max(17 * (layers as u64 - i) + latency + 5))
                    .min();
                let actual = plan(&m, &d).map(|p| p.pipeline_period_us);
                assert_eq!(actual, oracle.ok_or(Refusal::Capacity));
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 270);
}
#[test]
fn malformed_inventory_alias_and_disconnected_device_never_produce_a_plan() {
    let (mut m, mut d) = inventory(4);
    let mut trial = d.clone();
    trial[1].pool = d[0].pool;
    assert_eq!(plan(&m, &trial), Err(Refusal::Incompatible));
    trial = d.clone();
    trial[1].online = false;
    assert!(plan(&m, &trial).is_err());
    trial = d.clone();
    trial[1].compatibility = [6; 32];
    assert!(plan(&m, &trial).is_err());
    trial = d.clone();
    trial[1].incoming_bytes_s = 0;
    assert!(plan(&m, &trial).is_err());
    d[0].overhead = u64::MAX;
    assert_eq!(plan(&m, &d), Err(Refusal::Overflow));
    m.tensors[1].name = m.tensors[0].name.clone();
    assert_eq!(plan(&m, &d), Err(Refusal::Invalid));
    assert!(plan(&m, &[]).is_err());
}
