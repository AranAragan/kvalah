//! Private replay with the exact operator-provided, immutable Qwen subset.
//! No network, device keys, training pool, or test data enter this test.
use super::*;
use kvalah_core::{ErrorCode, KvalahError};
use std::{
    fs,
    io::{Seek, SeekFrom},
};

#[test]
#[ignore = "requires the approved private Qwen BF16 partition"]
fn verified_tail_reopens_at_first_missing_part() {
    let path =
        PathBuf::from(std::env::var_os("KVALAH_ENGINE02_APPROVED_SUBSET").expect("private subset"));
    assert!(path.is_absolute());
    let manifest = fs::read(path.join("manifest.json")).unwrap();
    assert_eq!(lab::digest(&manifest), tail::MANIFEST);
    let source = path.join("tail.safetensors");
    assert!(source.symlink_metadata().unwrap().is_file());
    let mut file = File::open(source).unwrap();
    let plan =
        StreamLayout::index_preferred(&mut file, WEIGHT_BYTES, AUTOMATIC_START_PART_BYTES).unwrap();
    assert_eq!(plan.sha256.to_string(), tail::FILE);
    assert_eq!(plan.bytes, WEIGHT_BYTES);
    assert_eq!(plan.parts.len(), 747);
    let tmp = tempfile::tempdir().unwrap();
    let open = || StreamStore::open_staging(tmp.path(), CAP).unwrap();
    let small = StreamStore::open_staging(tmp.path(), WEIGHT_BYTES - 1).unwrap();
    assert!(
        small
            .receive(&plan, |_, _| panic!("read before quota decision"))
            .is_err()
    );
    drop(small);
    let mut invalid = plan.clone();
    invalid.parts.swap(0, 1);
    assert_ne!(invalid.digest().unwrap(), plan.digest().unwrap());
    invalid.bytes = u64::MAX;
    assert!(invalid.validate().is_err());

    let mut pulls = Vec::new();
    let interrupted = open().receive(&plan, |index, _| {
        pulls.push(index);
        if index == 1 {
            return Err(KvalahError::new(
                ErrorCode::ChunkRetry,
                "stop after first barrier",
            ));
        }
        plan.read_part(&mut file, index)
    });
    assert_eq!(interrupted.unwrap_err().code, ErrorCode::ChunkRetry);
    assert_eq!(pulls, [0, 1]);
    assert!(!tmp.path().join(tail::FILE).exists());
    // Reopen the store, discard an incomplete body, then reject actual
    // damaged bytes. Neither can earn a durable acknowledgment.
    for truncate in [true, false] {
        let failure = open().receive(&plan, |index, _| {
            assert_eq!(index, 1);
            let mut body = plan.read_part(&mut file, index)?;
            if truncate {
                body.truncate(body.len() / 2);
            } else {
                body[0] ^= 1;
            }
            Ok(body)
        });
        assert_eq!(failure.unwrap_err().code, ErrorCode::ChunkRetry);
    }
    pulls.clear();
    let stored = open()
        .receive(&plan, |index, _| {
            pulls.push(index);
            plan.read_part(&mut file, index)
        })
        .unwrap();
    assert_eq!(pulls, (1..747).collect::<Vec<_>>());
    assert_eq!(stored.reused, 1);
    assert_eq!(stored.received, 746);
    assert_eq!(stored.wire_bytes, WEIGHT_BYTES - AUTOMATIC_START_PART_BYTES);
    let warm = open()
        .receive(&plan, |_, _| panic!("verified weights requested twice"))
        .unwrap();
    assert_eq!((warm.reused, warm.received, warm.wire_bytes), (747, 0, 0));
    let mut verified = open().contents(&plan).unwrap();
    verify_weights(&mut verified, &manifest, || Ok(())).unwrap();
    drop(verified);
    // Alter exactly one byte in our disposable cache, never in the source.
    let mut damaged = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(tmp.path().join(tail::FILE))
        .unwrap();
    damaged.seek(SeekFrom::Start(5680)).unwrap();
    let mut one = [0];
    damaged.read_exact(&mut one).unwrap();
    damaged.seek(SeekFrom::Start(5680)).unwrap();
    damaged.write_all(&[one[0] ^ 1]).unwrap();
    damaged.sync_all().unwrap();
    assert!(verify_weights(&mut damaged, &manifest, || Ok(())).is_err());
    drop(damaged);
    assert!(open().contents(&plan).is_err());
    println!(
        "real subset: 747 parts, 1 durable before reopen, 746 fetched, 0 warm bytes, 50 tensors checked"
    );
}

/// Read only a previously signed pair of attempts. This replay never opens
/// a socket or loads a signing key. Registration is the local trust anchor.
#[test]
#[ignore = "requires private Engine 02 signed recovery records"]
fn earlier_grant_cannot_cross_a_new_request() {
    let path = PathBuf::from(
        std::env::var_os("KVALAH_ENGINE02_RECOVERY_RECORDS").expect("private records"),
    );
    assert!(path.is_absolute());
    let d = Directory::open(&path).unwrap();
    let Profile::Delivery { registration: r } =
        serde_json::from_slice(&required(&d, "engine02.json").unwrap()).unwrap()
    else {
        panic!("delivery required")
    };
    assert!(r.recovery && r.coordinator && r.slot == 1);
    let read = |key: &str| -> Signed {
        let raw = d.read(key, FRAME as u64).unwrap().unwrap();
        serde_json::from_slice(&raw).unwrap()
    };
    let first = read("leg-1-request.json");
    let a: Hello = first.verify(r.peer(), true).unwrap();
    let second = read("leg-2-request.json");
    let b: Hello = second.verify(r.peer(), true).unwrap();
    assert!(a.session == b.session && a.binding != b.binding && a.leg == 1 && b.leg == 2);
    let mut envelope = read("leg-1-grant.json");
    let grant: Grant = envelope.verify(r.local(), false).unwrap();
    let next: Grant = read("leg-2-grant.json").verify(r.local(), false).unwrap();
    assert!(
        grant.job == next.job
            && grant.generation == next.generation
            && grant.layouts == next.layouts
    );
    assert_eq!(b.previous, Some(lab::digest(&encode(&envelope).unwrap())));
    assert!(grant.within_window(grant.deadline - 6));
    for t in [
        grant.deadline - 5,
        grant.deadline,
        grant.deadline + 1,
        u64::MAX,
    ] {
        assert!(!grant.within_window(t));
    }
    assert!(grant.verify(&r, &second, &b).is_err());
    assert!(next.verify(&r, &first, &a).is_err());
    assert!(envelope.verify::<Grant>(r.peer(), false).is_err());
    let mut input = d.read("x02.bin", 2 << 20).unwrap().unwrap();
    assert!(input.len() == activation_bytes(0) && lab::digest(&input) == grant.prefix.activation);
    assert!(finite_fp16(&input));
    assert!(!finite_fp16(&input[1..]));
    for bad in [0x7c00_u16, 0xfc00, 0x7e01] {
        input[..2].copy_from_slice(&bad.to_le_bytes());
        assert!(!finite_fp16(&input));
    }
    let mut bytes = STANDARD.decode(&envelope.payload).unwrap();
    bytes[0] ^= 1;
    envelope.payload = STANDARD.encode(&bytes);
    assert!(envelope.verify::<Grant>(r.local(), false).is_err());
    // Supply fresh in-memory negative inputs only while the real permission
    // is current. An expired historical trace must remain non-executable.
    if now().unwrap() + 10 < next.deadline {
        next.verify(&r, &second, &b).unwrap();
        for field in [
            "version",
            "recipient",
            "issuer",
            "contract",
            "generation",
            "attempt",
            "budget",
            "hello",
            "round",
        ] {
            let mut item = serde_json::to_value(&next).unwrap();
            item[field] = match field {
                "generation" | "attempt" | "budget" => json!(0),
                "round" => json!(1),
                _ => json!("invalid"),
            };
            let bad: Grant = serde_json::from_value(item).unwrap();
            assert!(bad.verify(&r, &second, &b).is_err());
        }
        let mut swapped = next;
        swapped.layout[2].parts.swap(0, 1);
        assert!(swapped.verify(&r, &second, &b).is_err());
        println!("live control accepted, malformed fields and reordered layout rejected");
    } else if now().unwrap() >= next.deadline {
        assert!(next.verify(&r, &second, &b).is_err());
        println!("expired signed control denied");
    }
}

#[test]
#[cfg(windows)]
#[ignore = "operator Mac enrollment from a real D2 attempt"]
fn mac_recovery_uses_the_second_en_shard() {
    let path = PathBuf::from(std::env::var_os("KVALAH_ENGINE02_MAC_RECORDS").unwrap());
    assert!(path.is_absolute());
    let d = Directory::open(&path).unwrap();
    let Profile::Delivery {
        registration: mut r,
    } = serde_json::from_slice(&required(&d, "engine02.json").unwrap()).unwrap()
    else {
        panic!()
    };
    assert!(r.coordinator && r.slot == 2 && !r.recovery);
    r.recovery = true;
    assert_eq!(r.scope().unwrap(), "en-resume-serve/2");
    r.coordinator = false;
    assert!(r.scope().is_err(), "Windows cannot enroll as Apple");
    r.coordinator = true;
    r.slot = 0;
    assert!(r.scope().is_err());
}

#[test]
#[ignore = "the six approved private Train descriptors"]
fn real_packets_bound_to_slot_and_sequence() {
    let path = PathBuf::from(std::env::var_os("KVALAH_ENGINE02_PACKETS").unwrap());
    let packets: Vec<Vec<Batch>> = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(packets.len(), 2);
    assert!(packets.iter().all(|slot| slot.len() == 3));
    for (slot, shard) in packets.iter().take(2).enumerate() {
        for (batch, packet) in shard.iter().take(3).enumerate() {
            let descriptor = slot + 2 * batch;
            packet.verify(descriptor).unwrap();
            assert!(packet.verify(descriptor ^ 1).is_err());
            assert!(packet.verify((descriptor + 2) % 6).is_err());
            let mut bad = serde_json::to_value(packet).unwrap();
            bad["lengths"][0] = json!(1);
            assert!(
                serde_json::from_value::<Batch>(bad)
                    .unwrap()
                    .verify(descriptor)
                    .is_err()
            );
        }
    }
}

#[test]
#[ignore = "read only operator-provided signed recovery records"]
fn earlier_break_cannot_witness_a_later_exit() {
    let path = PathBuf::from(std::env::var_os("KVALAH_ENGINE02_RECOVERY_RECORDS").unwrap());
    assert!(path.is_absolute());
    let d = Directory::open(&path).unwrap();
    let raw = required(&d, "engine02.json").unwrap();
    let Profile::Delivery { registration } = serde_json::from_slice(&raw).unwrap() else {
        panic!()
    };
    let raw_grant = d.read("leg-1-grant.json", FRAME as u64).unwrap().unwrap();
    let g: Grant = serde_json::from_slice::<Signed>(&raw_grant)
        .unwrap()
        .verify(registration.local(), false)
        .unwrap();
    let ctx = Context {
        shared: None,
        path: &path,
        d: &d,
        registration,
        pin: lab::digest(&raw),
        session: lab::Session {
            generation: g.generation,
            expires: g.deadline,
        },
        leg: 3,
        batch: 0,
        trace: Trace::new().unwrap(),
    };
    let pid = |n| {
        serde_json::from_slice::<Value>(&required(&d, &format!("leg-{n}-opening.json")).unwrap())
            .unwrap()["pid"]
            .as_u64()
            .unwrap() as u32
    };
    assert!(ctx.witness(pid(1), false).is_err());
    assert!(ctx.witness(pid(3), true).is_err());
    assert!(ctx.witness(pid(3), false).is_err());
    assert!(
        ctx.previous().is_err(),
        "legacy read grants must not continue a new chain"
    );
}

/// The original signed bytes stay on the operator's machine. Change only
/// decoded copies to exercise checks applied after authentication.
#[test]
#[ignore = "requires a completed cold EN transfer in the private lab"]
fn cold_receipt_amounts_conserve_each_artifact() {
    let path = PathBuf::from(std::env::var_os("KVALAH_ENGINE02_COLD_COMPLETE").unwrap());
    let d = Directory::open(&path).unwrap();
    let Profile::Delivery { registration: r } =
        serde_json::from_slice(&required(&d, "engine02.json").unwrap()).unwrap()
    else {
        panic!()
    };
    assert!(r.coordinator && !r.recovery);
    let signed = |name| -> Signed {
        serde_json::from_slice(&d.read(name, FRAME as u64).unwrap().unwrap()).unwrap()
    };
    let envelope = signed("grant.json");
    let mut g: Grant = envelope.verify(r.local(), false).unwrap();
    let delivered = signed("delivered.json");
    let mut v: Ready = delivered.verify(r.peer(), true).unwrap();
    assert!(delivered.verify::<Ready>(r.local(), true).is_err());
    assert_eq!(v.grant, lab::digest(&encode(&envelope).unwrap()));
    assert_eq!(g.leg, 0);
    assert_eq!(v.received, sizes(r.slot - 1));
    assert_eq!(v.reused, [0; 4]);
    assert!(v.valid_amounts(&g));
    for i in 0..4 {
        v.received[i] -= 1;
        assert!(!v.valid_amounts(&g));
        v.received[i] += 1;
        v.reused[i] = 1;
        assert!(!v.valid_amounts(&g));
        v.reused[i] = usize::MAX;
        assert!(!v.valid_amounts(&g));
        v.reused[i] = 0;
    }
    let l = &g.layout[2];
    let first = l.parts[0].bytes;
    let last = l.parts.last().unwrap().bytes;
    v.reused[2] = 1;
    v.received[2] = l.bytes - first;
    assert!(!v.valid_amounts(&g)); // no cache on a cold start
    g.leg = 2;
    assert!(v.valid_amounts(&g));
    v.received[2] = l.bytes - last;
    assert!(v.valid_amounts(&g));
    v.received[2] -= 1;
    assert!(!v.valid_amounts(&g));
    v.received[2] = 0;
    assert!(!v.valid_amounts(&g));
    v.reused[2] = l.parts.len();
    assert!(v.valid_amounts(&g));
    v.received[2] = 1;
    assert!(!v.valid_amounts(&g));
    assert_eq!(
        encode(&signed("delivered.json")).unwrap(),
        encode(&delivered).unwrap()
    );
}

// The historical fixture above can be expired. Exercise the positive path
// and each structural rejection at the signed issuance instant, offline.
// This never authorizes an old grant or re-signs a damaged envelope.
#[test]
#[ignore = "requires a completed private EN recovery profile"]
fn replay_completed_delivery_rejects_mixed_records() {
    let path = PathBuf::from(std::env::var_os("KVALAH_ENGINE02_RECOVERED").unwrap());
    assert!(path.is_absolute());
    let dir = Directory::open(&path).unwrap();
    let Profile::Delivery { registration: r } =
        serde_json::from_slice(&required(&dir, "engine02.json").unwrap()).unwrap()
    else {
        panic!()
    };
    assert!(r.coordinator && r.recovery);
    let read = |leg, name| {
        dir.read(&format!("leg-{leg}-{name}.json"), FRAME as u64)
            .unwrap()
            .unwrap()
    };
    let envelope = |leg, name| -> Signed { serde_json::from_slice(&read(leg, name)).unwrap() };
    let done: Value =
        serde_json::from_slice(&required(&dir, "delivery-complete.json").unwrap()).unwrap();
    let last = done["last"].as_u64().unwrap();
    assert!((6..=u64::from(supervisor::MAX_LEGS)).contains(&last));
    let mut previous = None;
    let mut finished = 0;
    for leg in 1..=last {
        let req = envelope(leg, "request");
        let hello: Hello = req.verify(r.peer(), true).unwrap();
        let mut signed = envelope(leg, "grant");
        let grant: Grant = signed.verify(r.local(), false).unwrap();
        assert_eq!(hello.previous, previous);
        assert_eq!(u64::from(hello.leg), leg);
        assert_eq!(hello.framing.as_deref(), Some(window::VERSION));
        assert_eq!(hello.quota, r.quota);
        let pin = lab::digest(&read(leg, "grant"));
        let shard = r.slot - 1 + 2 * usize::from(grant.round);
        grant.prefix.verify(shard).unwrap();
        let validate = |g: &Grant| g.validate_at(&r, &req, &hello, shard, grant.issued);
        validate(&grant).unwrap();
        assert!(
            grant
                .validate_at(&r, &req, &hello, shard, grant.deadline)
                .is_err()
        );
        assert_eq!(grant.round, finished);
        for field in [
            "generation",
            "worker_generation",
            "budget",
            "attempt",
            "recipient",
            "issuer",
            "shard",
            "contract",
            "leg",
            "hello",
            "job_until",
        ] {
            let mut item = serde_json::to_value(&grant).unwrap();
            item[field] = match field {
                "issuer" => json!(grant.recipient),
                "recipient" => json!(grant.issuer),
                "contract" | "hello" => json!(pin),
                "shard" => json!(grant.shard ^ 1),
                _ => json!(0),
            };
            let bad: Grant = serde_json::from_value(item).unwrap();
            assert!(validate(&bad).is_err(), "{field}");
        }
        let mut bad: Grant = signed.verify(r.local(), false).unwrap();
        bad.layout[2].parts.swap(0, 1);
        assert!(validate(&bad).is_err());
        let mut sig = STANDARD.decode(&signed.signature).unwrap();
        *sig.last_mut().unwrap() ^= 1;
        signed.signature = STANDARD.encode(sig);
        assert!(signed.verify::<Grant>(r.local(), false).is_err());
        if leg > 1 {
            let old = envelope(leg - 1, "request");
            let prior: Hello = old.verify(r.peer(), true).unwrap();
            assert!(
                grant
                    .validate_at(&r, &old, &prior, shard, grant.issued)
                    .is_err()
            );
        }
        if leg > last - 3 {
            let receipt = envelope(leg, "delivered");
            let mut ready: Ready = receipt.verify(r.peer(), true).unwrap();
            assert_eq!(ready.grant, pin);
            assert_eq!(ready.binding, hello.binding);
            assert!(ready.valid_amounts(&grant));
            if finished > 0 {
                assert_eq!(ready.reused[2], grant.layout[2].parts.len());
                assert_eq!(ready.received[2], 0);
            }
            ready.received[2] += 1;
            assert!(!ready.valid_amounts(&grant));
            assert_eq!(read(leg, "delivered"), encode(&receipt).unwrap());
            finished += 1;
        }
        assert_eq!(lab::digest(&read(leg, "grant")), pin);
        previous = Some(pin);
    }
    assert_eq!(finished, 3);
}
