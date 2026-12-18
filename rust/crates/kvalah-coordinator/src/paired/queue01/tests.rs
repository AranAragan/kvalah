use super::*;
fn grant() -> Grant {
    Grant {
        version: 1,
        operation: "u".into(),
        generation: 1,
        slot: 1,
        epoch: 0,
        id: 0,
        parent: QWEN.into(),
        input: "a".into(),
        runtime: "r".into(),
        issued_ms: 10000,
        lease_ms: LEASE,
        offline_ms: 0,
        rows: vec![vec![1]; 8],
    }
}
#[test]
fn bounds_expiry_and_unknown_operations() {
    let mut g = grant();
    assert!(g.fresh(4999).is_err());
    assert!(g.fresh(64999).is_ok());
    assert!(g.fresh(65000).is_err());
    assert!(g.fresh(u64::MAX).is_err());
    assert!(rows_ok(&g.rows));
    g.rows[4].push(151936);
    assert!(!rows_ok(&g.rows));
    assert!(!rows_ok(&vec![vec![1; 96]; 8]));
    let mut v = json!(g);
    v["path"] = "/tmp/foreign".into();
    assert!(serde_json::from_value::<Grant>(v).is_err());
    let mut j = Job {
        task: "queue01-3".into(),
        prompt: "queue01-t3f".into(),
        seed: 39017,
        generation: 1,
        limit: 1,
        experiment: "queue01-abc".into(),
    };
    j.validate().unwrap();
    assert!(j.fault(1, 2, 2));
    assert!(!j.fault(0, 2, 2));
    j.task = "queue01-1".into();
    assert!(j.validate().is_err());
    j.prompt = "queue01-t1".into();
    j.validate().unwrap();
    j.generation = 0;
    assert!(j.validate().is_err());
}
#[test]
fn lost_ack_reconciles_once_and_conflict_is_fenced() {
    let g = grant();
    let mut db = Journal::open(Path::new(":memory:")).unwrap();
    let mut r = json!({"operation":"u","parent":QWEN,"grant":digest(&json!(g)).unwrap(),"result":{"tokens":[0,1,2,3,4,5,6,7],"input":"a","device_peak":1}});
    assert!(commit(&mut db, &g, &r).unwrap());
    assert!(!commit(&mut db, &g, &r).unwrap());
    r["result"]["tokens"][0] = json!(4);
    assert!(commit(&mut db, &g, &r).is_err());
    r["result"]["tokens"][0] = json!(151936);
    assert!(check_answer(&g, &r).is_err());
    r["parent"] = json!("stale");
    assert!(check_answer(&g, &r).is_err());
}
#[test]
fn generation_runtime_and_data_are_bound() {
    let j = Job {
        task: "queue01-2m".into(),
        prompt: "queue01-t2m".into(),
        seed: 39017,
        generation: 1,
        limit: 1,
        experiment: "queue01-a".into(),
    };
    let f = Fleet {
        dir: Path::new("."),
        job: &j,
        members: &["device1".into(), "device2".into()],
        connect: &|_| panic!(),
    };
    let mut g = grant();
    g.operation = operation(&f.contract().unwrap(), 0, 0).unwrap();
    g.issued_ms = clock().unwrap();
    for (slot, epoch, rt) in [(0, 0, "r"), (1, 1, "r"), (1, 0, "x"), (1, 0, "r")] {
        assert!(g.valid(&f, epoch, slot, rt).is_err());
    }
    g.generation = 2;
    assert!(g.valid(&f, 0, 1, "r").is_err());
    assert_ne!(operation("a", 0, 0).unwrap(), operation("a", 1, 0).unwrap());
}

#[test]
fn recovery_is_an_explicit_two_device_diagnostic() {
    let mut j = Job {
        task: "queue01-2m".into(),
        prompt: "queue01-recovery".into(),
        seed: 39017,
        generation: 1,
        limit: 1,
        experiment: "queue01-recovery-check".into(),
    };
    assert!(j.validate().is_ok());
    assert!(j.fault(1, 1, 1));
    for (epoch, slot, id) in [(0, 1, 1), (1, 0, 0), (1, 1, 2), (1, 2, 2)] {
        assert!(!j.fault(epoch, slot, id));
    }
    for task in ["queue01-2r", "queue01-3", "queue01-1"] {
        j.task = task.into();
        assert!(j.validate().is_err());
    }
}

#[test]
fn reserve_the_whole_offline_window_before_dispatch() {
    let mut g = grant();
    assert!(g.dispatchable(39_999).is_ok());
    assert!(g.dispatchable(40_000).is_err());
    g.offline_ms = OFFLINE;
    assert!(g.dispatchable(34_999).is_ok());
    assert!(g.dispatchable(35_000).is_err());
    assert!(g.fresh(35_000).is_ok());
    assert!(g.dispatchable(4_999).is_err());
    assert!(g.dispatchable(u64::MAX).is_err());
}
