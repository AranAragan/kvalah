//! In-process, synthetic identities and sensors. Never a substitute for network acceptance.
use super::*;
#[test]
fn compaction_retains_replay_barriers_and_lost_ack() {
    let mut l = Lab::new();
    fs::write(l.dir.path().join("synthetic/input.txt"), "a").unwrap();
    let mut o = db(&l.dir, "compact-origin");
    let mut s = db(&l.dir, "compact-worker");
    o.db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    s.db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    let mut lost = None;
    let mut first = None;
    for id in 0..CAPACITY + 2 {
        // Independent deadlines per distinct job, never renewed on a retry.
        l.ctl = Control::new(Duration::from_secs(20));
        let job = l.task(Grant {
            id: format!("{id:032x}"),
            nonce: format!("{id:032x}"),
            ..grant()
        });
        o.register(&job).unwrap();
        let p = l.server(&mut s).receive(job.wire(), 100000).unwrap();
        let wire = l.run(&mut s, p, job.input(), &now).unwrap();
        let ack = o
            .commit(&job, l.worker.identity(), &wire, &l.origin, 100000)
            .unwrap();
        assert!(ack.fresh);
        if id == 1 {
            lost = Some((job, wire));
        } else {
            l.server(&mut s).acknowledge(job.wire(), &ack.ack).unwrap();
            if id == 0 {
                first = Some((job, wire));
            }
        }
    }
    drop((o, s));
    let mut o = db(&l.dir, "compact-origin");
    let mut s = db(&l.dir, "compact-worker");
    for store in [&o, &s] {
        assert!(
            store
                .db
                .query_row("SELECT count(*) FROM job", [], |r| r.get::<_, i64>(0))
                .unwrap()
                < CAPACITY
        );
    }
    let (a, wire) = lost.unwrap();
    assert_eq!(l.server(&mut s).resend(a.wire()).unwrap(), wire);
    let ack = o
        .commit(&a, l.worker.identity(), &wire, &l.origin, 110010)
        .unwrap();
    assert!(!ack.fresh);
    l.server(&mut s).acknowledge(a.wire(), &ack.ack).unwrap();
    let (a, wire) = first.unwrap();
    l.ctl = Control::new(Duration::from_secs(20));
    assert_eq!(o.register(&a), Err(Conflict));
    assert!(matches!(
        l.server(&mut s).receive(a.wire(), 100000),
        Err(Conflict)
    ));
    let mut g = a.task.grant.clone();
    g.id = "f".repeat(32);
    assert_eq!(o.register(&l.task(g)), Err(Conflict));
    let mut g = a.task.grant.clone();
    g.nonce = "f".repeat(32);
    assert_eq!(o.register(&l.task(g)), Err(Conflict));
    let mut bad: Receipt = verify(&wire, l.worker.identity(), RECEIPT).unwrap();
    bad.elapsed_ms += 1;
    assert!(matches!(
        o.commit(
            &a,
            l.worker.identity(),
            &l.worker.sign(RECEIPT, bad).unwrap(),
            &l.origin,
            100000
        ),
        Err(Conflict)
    ));
    println!(
        "{} signed commits with one ACK reconciled after restart",
        CAPACITY + 2
    );
}

#[test]
fn full_and_rollback_do_not_remove_inflight_work() {
    let l = Lab::new();
    let mut o = db(&l.dir, "full");
    o.db.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2048)
     INSERT INTO job SELECT 'org',i,1,i,i,'quarantined',NULL FROM n;",
    )
    .unwrap();
    let a = l.task(grant());
    assert_eq!(o.register(&a), Err(Full));
    o.db.execute_batch(
        "UPDATE job SET state='committed',receipt=x'41' WHERE task='1';
        CREATE TRIGGER no_write BEFORE INSERT ON job BEGIN SELECT RAISE(ABORT,'fault'); END;",
    )
    .unwrap();
    assert_eq!(o.register(&a), Err(Storage));
    assert_eq!(
        o.db.query_row("SELECT COUNT(*) FROM job", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        CAPACITY
    );
    assert_eq!(o.state(a.wire()).unwrap(), None);
}

#[test]
fn challenge_binds_capability_slot_and_revocation() {
    use hyper::{Request, StatusCode};
    let l = Lab::new();
    let grant = grant();
    let task = l.task(grant);
    let wrong = key();
    let worker = l.worker.identity().clone();
    let orig = l.origin.identity().clone();
    let cap = l.cap.clone();
    let mut slot =
        channel::Slot::open(l.origin, worker, task, db(&l.dir, "channel"), now().wall_ms).unwrap();
    let binding = channel::Enrollment::new(
        l.worker.identity(),
        [1; 32],
        kvalah_transport::CancellationToken::new(),
    );
    for route in ["challenge", "claim", "cancel", "receipt"] {
        let req = Request::post(format!("/v2/offload/1/{route}"))
            .body(bytes::Bytes::new())
            .unwrap();
        assert_eq!(slot.handle(req, 100000, &binding).status(), 403);
    }
    let mut post = |path: &str, data: Vec<u8>, enrolled| {
        slot.dispatch(
            Request::post(format!("/v2/offload/1/{path}"))
                .body(data.into())
                .unwrap(),
            now().wall_ms,
            enrolled,
        )
    };
    assert_eq!(
        post("challenge", vec![], false).status(),
        StatusCode::FORBIDDEN
    );
    let resp = post("challenge", vec![], true);
    let nonce = std::str::from_utf8(resp.body()).unwrap();
    let fake = cap.announce(&wrong, &orig, nonce, 105000).unwrap();
    assert_eq!(post("claim", fake, true).status(), 403);
    let offer = cap.announce(&l.worker, &orig, nonce, 105000).unwrap();
    assert_eq!(post("claim", offer.clone(), true).status(), 200);
    assert_eq!(post("claim", offer.clone(), true).status(), 403);
    let second = post("challenge", vec![], true);
    assert_eq!(second.status(), 200);
    let second = std::str::from_utf8(second.body()).unwrap();
    assert_ne!(nonce, second);
    assert_eq!(post("claim", offer, true).status(), 403);
    let fresh = cap.announce(&l.worker, &orig, second, 105000).unwrap();
    assert_eq!(post("claim", fresh, true).status(), 200);
    slot.revoke().unwrap();
    assert_eq!(
        slot.dispatch(
            Request::post("/v2/offload/1/challenge")
                .body(bytes::Bytes::new())
                .unwrap(),
            now().wall_ms,
            true
        )
        .status(),
        403
    );
}

use kvalah_governor::{Ledger, Policy, Sensors};
use kvalah_offload::egress::{TransferConsent, TransferRequest};
use kvalah_scheduler::MemoryPressure;
use std::{
    cell::Cell,
    fs,
    time::{Duration, Instant},
};
use tempfile::TempDir;

fn key() -> SignerId {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).unwrap();
    SignerId::new(SigningKey::from_bytes(&bytes)).unwrap()
}
fn now() -> Moment {
    Moment {
        wall_ms: 100000,
        monotonic_ms: 50000,
        day: 1,
        minute: 60,
    }
}
fn grant() -> Grant {
    Grant {
        id: "a".repeat(32),
        generation: 1,
        nonce: "b".repeat(32),
        expires: 110000,
        wall_ms: 4000,
        result_limit: 2048,
    }
}
fn db(d: &TempDir, name: &str) -> Journal {
    Journal::new(Connection::open(d.path().join(name)).unwrap()).unwrap()
}
struct Consent<'a>(&'a str);
impl TransferConsent for Consent<'_> {
    fn authorize(&self, t: &TransferRequest<'_>) -> bool {
        t.path == "input.txt"
            && t.worker == self.0
            && hex(t.workspace, 64)
            && hex(t.digest, 64)
            && t.bytes > 0
    }
}
struct Lab {
    dir: TempDir,
    origin: SignerId,
    worker: SignerId,
    cap: Capability,
    ws: Workspace,
    ctl: Control,
    dev: DeviceSnapshot,
    gov: Governor,
}
impl Lab {
    fn new() -> Self {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("synthetic");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("input.txt"), "verified α\n".repeat(1600)).unwrap();
        let ws = Workspace::open(&root, &[]).unwrap();
        let mut gov = Governor::new(Policy::default(), Ledger::default()).unwrap();
        gov.enable_locally(true);
        gov.set_sensors(Sensors {
            on_battery: Some(false),
            ram_observed_at: Some(now().wall_ms),
            ram_available_bytes: Some(16 << 30),
            idle_s: Some(900.),
            game: Some(false),
            temperature_c: Some(45.),
            memory_pressure: Some(MemoryPressure::Normal),
            ..Default::default()
        });
        let dev = DeviceSnapshot {
            approved: true,
            drained: false,
            consent: true,
            allowed_workloads: vec![Workload::Offload],
            heartbeat_at: Some(100000),
            transport_age_ms: Some(0),
            backend: Some(kvalah_protocol::dto::Backend::Mock),
            runtime: None,
            runtime_observed_at: None,
            model: None,
            calibration_key: None,
            preflight_ok: true,
            preflight_context: None,
            ram_sample_age_ms: Some(0),
            gpu_sample_age_ms: None,
            ram_available: Some(16 << 30),
            ram_reserve: Some(2 << 30),
            vram_free: None,
            vram_reserve: None,
            worker_limit: None,
            memory_pressure: MemoryPressure::Normal,
            temperature_c: Some(45.),
            temperature_limit_c: Some(80.),
            disk_available: Some(32 << 30),
            traffic_remaining: Some(1 << 30),
            cpu_budget_pct: Some(10),
            gpu_duty_pct: None,
            governor_allowed: true,
            busy: false,
        };
        Self {
            dir: d,
            origin: key(),
            worker: key(),
            cap: Capability::cpu(h(b"lab-only"), true),
            ws,
            ctl: Control::new(Duration::from_secs(20)),
            dev,
            gov,
        }
    }
    fn export(&self) -> Export {
        let k = key_id(self.worker.identity());
        // Each fresh origin export has its own deadline. Creating databases or
        // replaying an earlier receipt may already have consumed the lab clock.
        // Leave the worker's existing deadline untouched, including on retries.
        let export = Control::new(Duration::from_secs(20));
        self.ws
            .export_text("input.txt", &k, &Consent(&k), &export)
            .unwrap()
    }
    fn task(&self, g: Grant) -> Assignment {
        Assignment::issue(
            &self.origin,
            self.export(),
            g,
            self.cap.clone(),
            now().wall_ms,
        )
        .unwrap()
    }
    fn server<'a>(&'a self, store: &'a mut Journal) -> Worker<'a> {
        Worker {
            signer: &self.worker,
            origin: self.origin.identity(),
            local: self.cap.clone(),
            store,
        }
    }
    fn run(
        &mut self,
        store: &mut Journal,
        p: Pending,
        b: &[u8],
        clock: &dyn Fn() -> Moment,
    ) -> Result<Vec<u8>> {
        Worker {
            signer: &self.worker,
            origin: self.origin.identity(),
            local: self.cap.clone(),
            store,
        }
        .execute(
            p,
            b,
            &mut Host {
                governor: &mut self.gov,
                workspace: &self.ws,
                control: &self.ctl,
                device: &self.dev,
                clock,
            },
        )
    }
}
#[test]
fn separate_origin_export_cannot_renew_expired_worker_budget() {
    let mut l = Lab::new();
    l.ctl = Control::new(Duration::ZERO);
    assert!(l.ctl.check().is_err());
    let _job = l.task(grant());
    assert!(l.ctl.check().is_err());
}
#[test]
fn direct_enrollment_snapshot_and_replay() {
    let mut l = Lab::new();
    let a = l.task(grant());
    l.dev.backend = Some(kvalah_protocol::dto::Backend::NativeCpu);
    let mut s = db(&l.dir, "direct");
    let mut worker = Worker {
        signer: &l.worker,
        origin: l.origin.identity(),
        local: l.cap.clone(),
        store: &mut s,
    };
    let mut host = Host {
        governor: &mut l.gov,
        workspace: &l.ws,
        control: &l.ctl,
        device: &l.dev,
        clock: &now,
    };
    let mut send = |route: &str, body: Vec<u8>, approved| {
        channel::dispatch(
            &mut worker,
            hyper::Request::post(format!("/v2/offload/1/direct/{route}"))
                .body(body.into())
                .unwrap(),
            &mut host,
            approved,
        )
    };
    let mut frame = (a.wire().len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(a.wire());
    frame.extend_from_slice(a.input());
    assert_eq!(send("execute", frame.clone(), false).status(), 403);
    assert_eq!(send("execute?alt=2", frame.clone(), true).status(), 403);
    let mut other = frame.clone();
    *other.last_mut().unwrap() ^= 1;
    assert_eq!(send("execute", other, true).status(), 403);
    assert_eq!(
        send("execute", vec![5; channel::BODY_LIMIT + 1], true).status(),
        403
    );
    let good = send("execute", frame.clone(), true);
    assert_eq!(good.status(), 200);
    assert_eq!(send("execute", frame.clone(), true).status(), 403);
    frame.truncate(a.wire().len() + 4);
    frame.extend_from_slice(b"unsigned");
    assert_eq!(send("reconcile", frame, true).status(), 403);
}
#[test]
fn separate_consent_paths_secrets_and_snapshot() {
    let l = Lab::new();
    let k = key_id(l.worker.identity());
    assert!(
        l.ws.export_text("input.txt", &k, &Consent("other"), &l.ctl)
            .is_err()
    );
    let a = l.task(grant());
    let file = l.dir.path().join("synthetic/input.txt");
    assert!(!std::str::from_utf8(a.wire()).unwrap().contains("input.txt"));
    for p in ["../input.txt", "/input.txt", ".hidden", "./input.txt"] {
        assert!(l.ws.export_text(p, &k, &Consent(&k), &l.ctl).is_err());
    }
    fs::write(&file, "updated").unwrap();
    assert!(Assignment::restore(a.wire(), l.export(), l.origin.identity()).is_err());
    fs::write(&file, "z".repeat(65537)).unwrap();
    assert!(
        l.ws.export_text("input.txt", &k, &Consent(&k), &l.ctl)
            .is_err()
    );
    let secret = format!("{}{}{}", "-----BEGIN ", "PRIVATE", " KEY-----");
    fs::write(&file, &secret).unwrap();
    assert!(
        l.ws.export_text("input.txt", &k, &Consent(&k), &l.ctl)
            .is_err()
    );
    assert!(l.ws.check_import(secret.as_bytes(), &l.ctl).is_err());
    assert!(l.ws.check_import(b"text\0", &l.ctl).is_err());
}
#[test]
fn capability_and_task_verify_both_pins_domains_budgets_and_time() {
    let l = Lab::new();
    let a = l.task(grant());
    let mut s = db(&l.dir, "worker");
    let mut w = l.server(&mut s);
    let challenge = "c".repeat(32);
    let o = l.origin.identity();
    let k = l.worker.identity();
    let ad = l.cap.announce(&l.worker, o, &challenge, 103000).unwrap();
    assert_eq!(
        Capability::negotiate(&ad, k, o, &challenge, 100000).unwrap(),
        l.cap
    );
    assert!(Capability::negotiate(&ad, k, o, &"e".repeat(32), 100000).is_err());
    assert!(Capability::negotiate(&ad, k, o, &challenge, 103000).is_err());
    assert!(Capability::negotiate(&ad, k, key().identity(), &challenge, 100000).is_err());
    assert!(w.receive(&ad, 100000).is_err());
    let mut wire = a.wire().to_vec();
    wire.push(b' ');
    assert!(w.receive(&wire, 100000).is_err());
    let mut packet: Signed<Task> = serde_json::from_slice(a.wire()).unwrap();
    packet.body.grant.generation += 1;
    assert!(matches!(
        w.receive(&canon(&packet).unwrap(), 100000),
        Err(Denied)
    ));
    assert!(matches!(w.receive(a.wire(), 110000), Err(Expired)));
    let mut t = a.task.clone();
    t.manifest = h(b"changed");
    assert!(
        w.receive(&l.origin.sign(ASSIGN, t).unwrap(), 100000)
            .is_err()
    );
    let mut t = a.task.clone();
    t.cap.model = Some(h(b"model"));
    assert!(
        w.receive(&l.origin.sign(ASSIGN, t).unwrap(), 100000)
            .is_err()
    );
    assert!(
        w.receive(&key().sign(ASSIGN, &a.task).unwrap(), 100000)
            .is_err()
    );
    w.local.policy = h(b"another");
    assert!(w.receive(a.wire(), 100000).is_err());
    w.local = l.cap.clone();
    let other = key();
    w.signer = &other;
    assert!(w.receive(a.wire(), 100000).is_err());
    assert_eq!(s.state(a.wire()).unwrap(), None);
}
#[test]
fn restart_both_lost_ack_replay_stale_nonce_equivocation_and_exact_proof() {
    let mut l = Lab::new();
    let a = l.task(grant());
    let start = Instant::now();
    let wire = {
        let mut o = db(&l.dir, "origin");
        o.register(&a).unwrap();
        assert_eq!(o.register(&a), Err(Conflict));
        let mut s = db(&l.dir, "worker");
        let p = l.server(&mut s).receive(a.wire(), 100000).unwrap();
        assert!(matches!(
            l.server(&mut s).receive(a.wire(), 100000),
            Err(Conflict)
        ));
        l.run(&mut s, p, a.input(), &now).unwrap()
    };
    let a = Assignment::restore(a.wire(), l.export(), l.origin.identity()).unwrap();
    let mut s = db(&l.dir, "worker");
    assert_eq!(s.after_restart().unwrap(), 0);
    assert_eq!(l.server(&mut s).resend(a.wire()).unwrap(), wire);
    assert!(
        matches!(l.server(&mut s).receive_once(a.wire(),100000),Ok(Redelivery::Receipt(v)) if v==wire)
    );
    assert!(matches!(
        l.server(&mut s).receive_once(a.wire(), 110000),
        Err(Expired)
    ));
    let k = l.worker.identity();
    let r: Receipt = verify(&wire, k, RECEIPT).unwrap();
    let ack = {
        let mut o = db(&l.dir, "origin");
        for change in 0..5 {
            let mut bad = r.clone();
            match change {
                0 => bad.range[1] -= 1,
                1 => bad.snapshot = h(b"new"),
                2 => bad.generation += 1,
                3 => bad.output = Some(h(b"fake")),
                _ => bad.output_digest = h(b"other"),
            }
            assert!(
                o.commit(
                    &a,
                    k,
                    &l.worker.sign(RECEIPT, bad).unwrap(),
                    &l.origin,
                    100000
                )
                .is_err()
            );
        }
        assert!(o.commit(&a, k, &wire, &l.origin, 110000).is_err());
        let result = o.commit(&a, k, &wire, &l.origin, 100000).unwrap();
        assert!(result.fresh);
        assert_eq!(result.output, Some(h(a.input())));
        result.ack
    };
    let mut o = db(&l.dir, "origin");
    let copy = o.commit(&a, k, &wire, &l.origin, 110001).unwrap();
    assert!(!copy.fresh);
    assert_eq!(copy.ack, ack);
    let mut bad = r;
    bad.elapsed_ms += 1;
    assert!(matches!(
        o.commit(
            &a,
            k,
            &l.worker.sign(RECEIPT, bad).unwrap(),
            &l.origin,
            100000
        ),
        Err(Conflict)
    ));
    let mut w = l.server(&mut s);
    assert!(w.acknowledge(a.wire(), &wire).is_err());
    w.acknowledge(a.wire(), &ack).unwrap();
    w.acknowledge(a.wire(), &ack).unwrap();
    assert!(w.receive(a.wire(), 100000).is_err());
    let mut g = grant();
    g.generation += 1;
    assert!(w.receive(l.task(g.clone()).wire(), 100000).is_err());
    g.nonce = "e".repeat(32);
    let next = l.task(g);
    w.receive(next.wire(), 100000).unwrap();
    o.register(&next).unwrap();
    assert!(w.resend(a.wire()).is_err());
    assert!(o.commit(&a, k, &wire, &l.origin, 100000).is_err());
    println!(
        "next06 {}",
        serde_json::json!({"kind":"isolated-contract","test_us":start.elapsed().as_micros(),"worker":k.spki_base64().unwrap(),"origin":l.origin.identity().spki_base64().unwrap(),"source":"verified α\n","repeat":1600,"task":STANDARD.encode(a.wire()),"receipt":STANDARD.encode(wire),"ack":STANDARD.encode(ack)})
    );
}

#[test]
fn cancellation_before_and_during_hash_duplicate_cancel_and_wrong_generation() {
    for interrupt in [false, true] {
        let mut l = Lab::new();
        let a = l.task(grant());
        let mut s = db(&l.dir, "worker");
        let mut o = db(&l.dir, "origin");
        o.register(&a).unwrap();
        let p = l.server(&mut s).receive(a.wire(), 100000).unwrap();
        let action = a.cancel(&l.origin, 107000).unwrap();
        assert_eq!(
            l.server(&mut s).cancel(a.wire(), &action, 107000),
            Err(Denied)
        );
        assert!(a.cancel(&key(), 107000).is_err());
        let other = l.task(Grant {
            generation: 2,
            ..grant()
        });
        assert!(
            l.server(&mut s)
                .cancel(a.wire(), &other.cancel(&l.origin, 107000).unwrap(), 100001)
                .is_err()
        );
        if !interrupt {
            l.server(&mut s).cancel(a.wire(), &action, 100000).unwrap();
        }
        let mut second = db(&l.dir, "worker");
        let calls = Cell::new(0);
        let hit = Cell::new(false);
        let mut cancel = Worker {
            signer: &l.worker,
            origin: l.origin.identity(),
            local: l.cap.clone(),
            store: &mut second,
        };
        let active = Worker {
            signer: &l.worker,
            origin: l.origin.identity(),
            local: l.cap.clone(),
            store: &mut s,
        };
        let signal = std::cell::RefCell::new(&mut cancel);
        let clock = || {
            calls.set(calls.get() + 1);
            if interrupt && calls.get() == 3 {
                let mut peer = signal.borrow_mut();
                assert_eq!(
                    peer.store.state(a.wire()).unwrap().as_deref(),
                    Some("running")
                );
                let frame = || {
                    let mut bytes = (a.wire().len() as u32).to_be_bytes().to_vec();
                    bytes.extend_from_slice(a.wire());
                    bytes.extend_from_slice(&action);
                    hyper::Request::post("/v2/offload/1/direct/cancel")
                        .body(bytes::Bytes::from(bytes))
                        .unwrap()
                };
                assert_eq!(
                    channel::stop_dispatch(&mut peer, frame(), false, 100000).status(),
                    403
                );
                assert_eq!(
                    channel::stop_dispatch(&mut peer, frame(), true, 100000).status(),
                    200
                );
                assert_eq!(
                    peer.store.state(a.wire()).unwrap().as_deref(),
                    Some("cancelling")
                );
                hit.set(true);
            }
            now()
        };
        let wire = {
            // No worker execution happened during the two origin exports.
            // Start the single execution clock here so the cancellation
            // assertion cannot be satisfied by an expired fixture instead.
            let execution = Control::new(Duration::from_secs(20));
            let mut w = active;
            w.execute(
                p,
                a.input(),
                &mut Host {
                    governor: &mut l.gov,
                    workspace: &l.ws,
                    control: &execution,
                    device: &l.dev,
                    clock: &clock,
                },
            )
            .unwrap()
        };
        assert_eq!(hit.get(), interrupt);
        l.server(&mut s).cancel(a.wire(), &action, 100000).unwrap();
        let result = o
            .commit(&a, l.worker.identity(), &wire, &l.origin, 100000)
            .unwrap();
        assert!(result.fresh && result.output.is_none());
    }
}
#[test]
fn fail_closed_memory_consent_governor_expiry_input_and_uncertain_restart() {
    for problem in 0..7 {
        let mut l = Lab::new();
        let a = l.task(grant());
        let mut s = db(&l.dir, "worker");
        let p = l.server(&mut s).receive(a.wire(), 100000).unwrap();
        let mut input = a.input().to_vec();
        match problem {
            0 => input[1] ^= 1,
            1 => l.dev.ram_available = Some(16),
            2 => l.gov.enable_locally(false),
            3 => l.dev.consent = false,
            4 => l.dev.ram_sample_age_ms = Some(1000000),
            5 => {
                transition(&s.db, &p.digest, "verified", "running").unwrap();
                drop(s);
                s = db(&l.dir, "worker");
                assert_eq!(s.after_restart().unwrap(), 1);
            }
            _ => (),
        }
        let calls = Cell::new(0);
        let time = || {
            calls.set(calls.get() + 1);
            let mut t = now();
            if problem == 6 && calls.get() >= 2 {
                t.monotonic_ms += 4000;
                t.wall_ms += 4000;
            }
            t
        };
        let err = l.run(&mut s, p, &input, &time).unwrap_err();
        assert_eq!(
            err,
            match problem {
                0 => Invalid,
                5 => Conflict,
                6 => Quarantined,
                _ => Denied,
            }
        );
        assert_eq!(
            s.state(a.wire()).unwrap().as_deref(),
            Some(if problem >= 5 {
                "quarantined"
            } else {
                "rejected"
            })
        );
        assert!(l.server(&mut s).receive(a.wire(), 100000).is_err());
        assert!(l.server(&mut s).resend(a.wire()).is_err());
    }
}

#[test]
fn expired_queued_task_is_fenced_and_unavailable_peer_is_not_eligible() {
    let mut l = Lab::new();
    let a = l.task(grant());
    let mut s = db(&l.dir, "queue");
    let p = l.server(&mut s).receive(a.wire(), 100000).unwrap();
    let clock = || Moment {
        wall_ms: 110000,
        ..now()
    };
    assert_eq!(l.run(&mut s, p, a.input(), &clock), Err(Expired));
    assert_eq!(s.state(a.wire()).unwrap().as_deref(), Some("quarantined"));
    let other = l.task(Grant {
        generation: 2,
        nonce: "c".repeat(32),
        ..grant()
    });
    assert!(matches!(
        l.server(&mut s).receive(other.wire(), 100000),
        Err(Conflict)
    ));
    let origin = l.origin.identity();
    let challenge = "e".repeat(32);
    let cap = Capability::cpu(h(b"offline"), false);
    let ad = cap.announce(&l.worker, origin, &challenge, 103000).unwrap();
    assert_eq!(
        Capability::negotiate(&ad, l.worker.identity(), origin, &challenge, 100000),
        Err(Denied)
    );
    assert!(Assignment::issue(&l.origin, l.export(), grant(), cap, 100000).is_err());
}

#[test]
fn lost_ack_after_new_generation_recovers_without_a_second_effect() {
    let mut l = Lab::new();
    fs::write(l.dir.path().join("synthetic/input.txt"), "a").unwrap();
    let mut origin = db(&l.dir, "receipt-origin");
    let mut worker = db(&l.dir, "receipt-worker");
    let first = l.task(grant());
    origin.register(&first).unwrap();
    let p = l.server(&mut worker).receive(first.wire(), 100000).unwrap();
    let wire = l.run(&mut worker, p, first.input(), &now).unwrap();
    let committed = origin
        .deliver_receipt(&first, l.worker.identity(), &wire, &l.origin, 100000)
        .unwrap();
    assert!(committed.fresh);
    drop((origin, worker));
    let mut origin = db(&l.dir, "receipt-origin");
    let mut worker = db(&l.dir, "receipt-worker");
    let second = l.task(Grant {
        generation: 2,
        nonce: "c".repeat(32),
        ..grant()
    });
    origin.register(&second).unwrap();
    assert!(
        l.server(&mut worker)
            .receive(second.wire(), 100001)
            .is_err()
    );
    let resend = l.server(&mut worker).resend(first.wire()).unwrap();
    assert_eq!(wire, resend);
    assert!(
        origin
            .commit(&first, l.worker.identity(), &wire, &l.origin, 100002)
            .is_err()
    );
    let mut changed: Receipt = verify(&wire, l.worker.identity(), RECEIPT).unwrap();
    changed.elapsed_ms += 1;
    let altered = l.worker.sign(RECEIPT, changed).unwrap();
    assert!(
        origin
            .deliver_receipt(&first, l.worker.identity(), &altered, &l.origin, 100002)
            .is_err()
    );
    assert!(
        origin
            .deliver_receipt(&second, l.worker.identity(), &wire, &l.origin, 100002)
            .is_err()
    );
    assert!(
        origin
            .deliver_receipt(&first, l.origin.identity(), &wire, &l.origin, 100002)
            .is_err()
    );
    let copy = origin
        .deliver_receipt(&first, l.worker.identity(), &resend, &l.origin, 110001)
        .unwrap();
    assert!(!copy.fresh && copy.output.is_none());
    assert_eq!(copy.ack, committed.ack);
    l.server(&mut worker)
        .acknowledge(first.wire(), &copy.ack)
        .unwrap();
    let next = l
        .server(&mut worker)
        .receive(second.wire(), 100003)
        .unwrap();
    let wire2 = l.run(&mut worker, next, second.input(), &now).unwrap();
    assert!(
        origin
            .deliver_receipt(&second, l.worker.identity(), &wire2, &l.origin, 100004)
            .unwrap()
            .fresh
    );
    assert!(l.server(&mut worker).receive(first.wire(), 100004).is_err());
    // Archive the exact g1 receipt, force a full epoch and then restart.
    origin
        .db
        .execute_batch(
            "INSERT INTO sealed SELECT * FROM job WHERE gen=1;
        DELETE FROM job WHERE gen=1;
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<16383)
        INSERT INTO sealed SELECT 'other',i,1,i,i,'committed',x'41' FROM n;",
        )
        .unwrap();
    let tx = origin.db.transaction().unwrap();
    Journal::compact(&tx).unwrap();
    tx.commit().unwrap();
    drop(origin);
    let mut origin = db(&l.dir, "receipt-origin");
    assert_eq!(
        origin
            .deliver_receipt(&first, l.worker.identity(), &wire, &l.origin, 120000)
            .unwrap()
            .ack,
        copy.ack
    );
    assert_eq!(
        origin.register(&l.task(Grant {
            id: "e".repeat(32),
            ..grant()
        })),
        Err(Conflict)
    );
    origin
        .db
        .execute(
            "UPDATE closed_records SET receipt=x'00' WHERE digest=?1",
            [h(first.wire())],
        )
        .unwrap();
    assert!(
        origin
            .deliver_receipt(&first, l.worker.identity(), &wire, &l.origin, 120000)
            .is_err()
    );
}

#[test]
fn rejected_barriers_rotate_without_a_receipt_and_survive_rollback() {
    let l = Lab::new();
    let mut o = db(&l.dir, "denials");
    o.db.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2048)
        INSERT INTO job SELECT 'org',i,1,i,i,'rejected',NULL FROM n;",
    )
    .unwrap();
    let a = l.task(grant());
    o.db.execute_batch(
        "CREATE TRIGGER fail_insert BEFORE INSERT ON job BEGIN SELECT RAISE(ABORT,'fault'); END;",
    )
    .unwrap();
    assert_eq!(o.register(&a), Err(Storage));
    assert_eq!(
        o.db.query_row("SELECT count(*) FROM closed_records", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    o.db.execute_batch("DROP TRIGGER fail_insert").unwrap();
    o.register(&a).unwrap();
    assert_eq!(
        o.db.query_row(
            "SELECT count(*) FROM closed_records WHERE state='rejected' AND receipt IS NULL",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        256
    );
}
