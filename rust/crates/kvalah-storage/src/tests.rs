use crate::*;
use kvalah_core::{AssignmentId, DeviceId, Timestamp};
use kvalah_protocol::hash::sha256;
use kvalah_security::ReplayStore;
use rusqlite::{Connection, params};
use serde_json::json;
use std::{
    io::{self, Cursor as Bytes},
    sync::{Arc, Barrier, mpsc},
    time::Duration,
};

fn timestamp(n: u64) -> Timestamp {
    Timestamp::try_from(n).unwrap()
}
fn profile(dir: &std::path::Path) -> Profile {
    Profile::create(&dir.join("profile"), Backend::Rust).unwrap()
}
fn start(p: &Profile) -> Storage {
    Storage::open(p.clone(), "isolated-test", 8).unwrap()
}

#[cfg(windows)]
#[test]
fn windows_sqlite_handles_release_before_disposable_profile_cleanup() {
    use std::os::windows::fs::OpenOptionsExt;

    const DELETE_ACCESS: u32 = 0x0001_0000;
    const ERROR_SHARING_VIOLATION: i32 = 32;

    let temp = kvalah_platform::private_tempdir().unwrap();
    let profile = profile(temp.path());
    let database = temp
        .path()
        .join("profile")
        .join(Store::Coordinator.relative_path());
    let writer = start(&profile);
    let access = || {
        std::fs::OpenOptions::new()
            .access_mode(DELETE_ACCESS)
            .open(&database)
    };
    assert_eq!(
        access().unwrap_err().raw_os_error(),
        Some(ERROR_SHARING_VIOLATION)
    );

    // Keep the sender alive while checking the close acknowledgement.
    writer.close().unwrap().wait().unwrap();
    drop(access().unwrap());
    drop(writer);
    let path = temp.path().to_owned();
    temp.close().unwrap();
    assert!(!path.exists());
}

#[test]
fn legacy_outbox_publishes_atomically_and_fences_acknowledgements() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let path = temp.path().join("outbox");
    std::fs::create_dir(&path).unwrap();
    let abandoned = path.join("outbox-stage-unfinished");
    std::fs::create_dir(&abandoned).unwrap();
    std::fs::write(abandoned.join("update.safetensors"), b"interrupted").unwrap();
    let outbox = FileOutbox::open(&path).unwrap();
    assert!(outbox.pending().unwrap().is_empty());
    let bytes = b"synthetic fixture bytes";
    let payload = sha256(bytes);
    let key = sha256(format!("kc2-update|task-fixture|lease-fixture|{payload}").as_bytes());
    let metadata = serde_json::to_vec(
        &json!({"key":key,"task":{"task_id":"task-fixture","lease_id":"lease-fixture"},
        "payload_sha256":payload,"bytes":bytes.len(),"state":"pending","created_at":1}),
    )
    .unwrap();
    assert!(
        outbox
            .put(&metadata, b"different bytes".as_slice())
            .is_err()
    );
    assert!(outbox.pending().unwrap().is_empty());
    assert_eq!(outbox.put(&metadata, bytes.as_slice()).unwrap().key, key);
    assert_eq!(outbox.put(&metadata, bytes.as_slice()).unwrap().key, key);
    assert_eq!(outbox.pending().unwrap().len(), 1);
    let status = json!({"update_id":"upd-fixture","task_id":"task-fixture","state":"accepted",
        "round_state":"COMMITTED","payload_sha256":payload});
    outbox
        .note_delivery(key, DeliveryState::AwaitingAck, None, timestamp(2))
        .unwrap();
    assert_eq!(outbox.recoverable().unwrap().len(), 1);
    outbox
        .note_delivery(key, DeliveryState::Committed, Some(&status), timestamp(3))
        .unwrap();
    outbox
        .note_delivery(key, DeliveryState::Accepted, Some(&status), timestamp(4))
        .unwrap();
    assert!(outbox.recoverable().unwrap().is_empty());
    let persisted: serde_json::Value =
        serde_json::from_slice(&outbox.record(key).unwrap()).unwrap();
    assert_eq!(persisted["state"], "committed");
}

#[test]
fn terminal_evaluation_keeps_receipt_and_unblocks_the_next_entry() {
    use std::io::Read;
    let tmp = kvalah_platform::private_tempdir().unwrap();
    let outbox = FileOutbox::open(tmp.path()).unwrap();
    let stage = |id: &str, value: &[u8], at| {
        let payload = sha256(value);
        let key = sha256(format!("kc2-update|{id}|{id}|{payload}").as_bytes());
        let meta = json!({"key":key,"scope":"fusion-evaluation","evaluation_id":"run-fixture",
            "task":{"task_id":id,"lease_id":id},"payload_sha256":payload,"bytes":value.len(),
            "created_at":at,"state":"pending"});
        outbox
            .put(&serde_json::to_vec(&meta).unwrap(), value)
            .unwrap()
            .key
    };
    let first = stage("eval-a", b"original signed receipt A", 1);
    let second = stage("eval-b", b"original signed receipt B", 2);
    let expired = json!({"status":"EXPIRED","assignment_id":"eval-a","evaluation_id":"run-fixture","receipt_sha256":null});
    let mut invalid = expired.clone();
    invalid["evaluation_id"] = json!("wrong-run");
    assert!(
        outbox
            .retire_evaluation(first, &invalid, timestamp(3))
            .is_err()
    );
    assert_eq!(outbox.pending().unwrap().len(), 2);
    outbox
        .retire_evaluation(first, &expired, timestamp(4))
        .unwrap();
    let reopened = FileOutbox::open(tmp.path()).unwrap();
    assert_eq!(reopened.pending().unwrap()[0].key, second);
    reopened
        .retire_evaluation(first, &expired, timestamp(5))
        .unwrap();
    let retired: serde_json::Value =
        serde_json::from_slice(&reopened.record(first).unwrap()).unwrap();
    assert_eq!(retired["closed_at"], 4);
    assert_eq!(retired["result"], expired);
    let mut original = Vec::new();
    reopened
        .bytes(first)
        .unwrap()
        .read_to_end(&mut original)
        .unwrap();
    assert_eq!(original, b"original signed receipt A");
}

#[test]
fn committed_receipts_are_retained_when_the_active_outbox_hits_4096() {
    outbox_retains_terminal_records([
        "committed",
        "committed",
        "committed",
        "committed",
        "committed",
    ]);
}

#[test]
fn expired_cancelled_rejected_and_restart_records_make_room_without_discarding_payloads() {
    outbox_retains_terminal_records([
        "cancelled",
        "expired",
        "restart_required",
        "rejected",
        "pending",
    ]);
}

fn outbox_retains_terminal_records(states: [&str; 5]) {
    let tmp = kvalah_platform::private_tempdir().unwrap();
    let bytes = b"finished result";
    let digest = sha256(bytes);
    let make_entry = |id, state| {
        let name = format!("job-{id}");
        let key = sha256(format!("kc2-update|{name}|{name}|{digest}").as_bytes());
        let metadata =
            serde_json::to_vec(&json!({"key":key,"task":{"task_id":name,"lease_id":name},
            "payload_sha256":digest,"bytes":bytes.len(),"created_at":id,"state":state}))
            .unwrap();
        (key, metadata)
    };
    for id in 0..4096 {
        let (key, metadata) = make_entry(id, states[id % states.len()]);
        let entry = tmp.path().join(key.to_string());
        std::fs::create_dir(&entry).unwrap();
        std::fs::write(entry.join("meta.json"), &metadata).unwrap();
        std::fs::write(entry.join("update.safetensors"), bytes).unwrap();
    }
    let outbox = FileOutbox::open(tmp.path()).unwrap();
    let (key, metadata) = make_entry(4096, "pending");
    assert_eq!(outbox.put(&metadata, bytes.as_slice()).unwrap().key, key);
    let reopened = FileOutbox::open(tmp.path()).unwrap();
    assert_eq!(
        reopened.pending().unwrap().len(),
        1 + (0..4096)
            .filter(|id| states[id % states.len()] == "pending")
            .count()
    );
    let retained = tmp
        .path()
        .join("retained")
        .read_dir()
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let name = retained
        .path()
        .read_dir()
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name();
    let committed = name.to_str().unwrap().parse().unwrap();
    assert_eq!(
        reopened.bytes(committed).unwrap().metadata().unwrap().len(),
        bytes.len() as u64
    );
}
fn seed(storage: &Storage) {
    storage.transaction(Store::Coordinator,|tx|{
        for id in ["dev-a","dev-b"] {
            tx.execute("INSERT INTO devices(id,public_key,alias,state,created_at,session_id) VALUES(?,?,?,'active',0,'ses-1')",
                params![id,id,id]).map_err(sql_error)?;
        }
        Ok(())
    }).unwrap().wait().unwrap();
}

#[cfg(unix)]
#[test]
fn sqlite_keeps_nofollow_for_database_and_directory_links() {
    use std::os::unix::fs::symlink;

    let temp = kvalah_platform::private_tempdir().unwrap();
    let real = temp.path().canonicalize().unwrap();
    let database = real.join("source.sqlite");
    drop(crate::sqlite::connect_writer(&database, false, Duration::from_secs(1)).unwrap());
    assert!(ReadOnly::open(&database).is_ok());

    #[cfg(target_os = "macos")]
    for (alias, physical) in [("/var", "/private/var"), ("/tmp", "/private/tmp")] {
        if let Ok(suffix) = database.strip_prefix(physical) {
            assert!(ReadOnly::open(&std::path::Path::new(alias).join(suffix)).is_ok());
        }
    }

    let linked_file = real.join("linked.sqlite");
    let linked_dir = real.join("linked-directory");
    symlink(&database, &linked_file).unwrap();
    symlink(&real, &linked_dir).unwrap();
    assert!(ReadOnly::open(&linked_file).is_err());
    assert!(ReadOnly::open(&linked_dir.join("source.sqlite")).is_err());
}

#[test]
fn four_stores_snapshot_rehearsal_and_writer_generations() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let profile = profile(temp.path());
    let storage = start(&profile);
    assert_eq!(
        profile.writer(Backend::Rust).err().unwrap().code,
        ErrorCode::Conflict
    );
    assert_eq!(
        profile.writer(Backend::Node).err().unwrap().code,
        ErrorCode::Conflict
    );
    seed(&storage);
    let first = storage.inspect(Store::Fusion).unwrap().wait().unwrap();
    assert_eq!(first.logical.rows.len(), 12);
    for feature in [
        FusionFeature::Training,
        FusionFeature::Evaluation,
        FusionFeature::Composition,
    ] {
        storage.activate_fusion(feature).unwrap().wait().unwrap();
        storage.activate_fusion(feature).unwrap().wait().unwrap();
    }
    for (store, n) in [
        (Store::Coordinator, 18),
        (Store::Fusion, 29),
        (Store::StepOutbox, 1),
        (Store::StoragePeer, 1),
    ] {
        let report = storage.inspect(store).unwrap().wait().unwrap();
        assert_eq!(report.logical.rows.len(), n);
        assert!(report.diagnostics.query_only && report.diagnostics.foreign_keys);
        assert_eq!(report.diagnostics.synchronous, 2);
        assert_eq!(report.diagnostics.integrity_check, "ok");
        assert_eq!(report.diagnostics.foreign_key_violations, 0);
    }
    let data = b"bounded synthetic CAS".to_vec();
    let item = Artifact {
        sha256: sha256(&data),
        bytes: data.len() as u64,
    };
    assert!(
        storage
            .publish_coordinator(item, "fixture".into(), 12, Bytes::new(data.clone()))
            .unwrap()
            .wait()
            .unwrap()
    );
    assert!(
        !storage
            .publish_coordinator(item, "fixture".into(), 12, Bytes::new(data))
            .unwrap()
            .wait()
            .unwrap()
    );
    let backup = temp.path().join("backup");
    let saved = storage.backup(backup.clone()).unwrap().wait().unwrap();
    assert_eq!(verify_snapshot(&backup).unwrap().watermark, saved.watermark);
    let reader = ReadOnly::open(&backup.join(Store::Coordinator.relative_path())).unwrap();
    assert_eq!(
        reader
            .connection()
            .query_row("SELECT count(*) FROM devices", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert!(
        reader
            .connection()
            .execute("DELETE FROM devices", [])
            .is_err()
    );
    storage
        .transaction(Store::Coordinator, |tx| {
            tx.execute("UPDATE devices SET alias='current' WHERE id='dev-a'", [])
                .map_err(sql_error)
        })
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(
        storage
            .handoff_to_node(saved.watermark)
            .unwrap()
            .wait()
            .unwrap_err()
            .code,
        ErrorCode::Stale
    );
    let restored = restore_snapshot(&backup, &temp.path().join("restored"), Backend::Rust).unwrap();
    let copy = start(&restored);
    assert_eq!(copy.watermark().unwrap().wait().unwrap(), saved.watermark);
    copy.close().unwrap().wait().unwrap();
    let watermark = storage.watermark().unwrap().wait().unwrap();
    let next = storage.handoff_to_node(watermark).unwrap().wait().unwrap();
    assert_eq!(next.generation, 2);
    assert_eq!(
        storage.watermark().unwrap().wait().unwrap_err().code,
        ErrorCode::Stale
    );
    assert_eq!(
        profile.writer(Backend::Rust).err().unwrap().code,
        ErrorCode::Stale
    );
    let selected = profile
        .writer(Backend::Node)
        .unwrap()
        .handoff_closed_node(watermark)
        .unwrap();
    assert_eq!(selected.generation, 3);
}

#[test]
fn atomic_replay_across_devices_and_restarts() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let p = profile(temp.path());
    let storage = start(&p);
    seed(&storage);
    let replay = PersistentReplay::new(storage.clone(), ReplayContext::Enrollment);
    let nonce = "00000000000000000000000000000001";
    let start = Arc::new(Barrier::new(2));
    let jobs = ["dev-a", "dev-b"].map(|device| {
        let (replay, start) = (replay.clone(), start.clone());
        std::thread::spawn(move || {
            start.wait();
            replay.claim(nonce, &device.parse().unwrap(), timestamp(100))
        })
    });
    let items = jobs.map(|t| t.join().unwrap());
    assert_eq!(items.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        items.into_iter().find_map(|r| r.err()).unwrap().code,
        ErrorCode::Replay
    );
    storage.close().unwrap().wait().unwrap();
    let reopened = PersistentReplay::new(
        start_storage(&p),
        ReplayContext::Session("ses-1".parse().unwrap()),
    );
    let device: DeviceId = "dev-a".parse().unwrap();
    assert_eq!(
        reopened
            .claim(nonce, &device, timestamp(241_100))
            .unwrap_err()
            .code,
        ErrorCode::Replay
    );
    reopened.claim(nonce, &device, timestamp(241_101)).unwrap();
    assert_eq!(
        reopened
            .claim("00000000000000000000000000000002", &device, timestamp(100))
            .unwrap_err()
            .code,
        ErrorCode::ClockSkew
    );
}

fn start_storage(p: &Profile) -> Storage {
    start(p)
}

#[test]
fn bounded_queue_savepoint_and_real_busy_and_full() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let profile = profile(temp.path());
    let s = Storage::open(profile, "bounded-test", 1).unwrap();
    let (started, running) = mpsc::channel();
    let (release, ready) = mpsc::channel();
    let first = s
        .transaction(Store::Coordinator, move |tx| {
            assert_eq!(std::thread::current().name(), Some("kvalah-sqlite-writer"));
            started.send(()).unwrap();
            ready.recv().unwrap();
            {
                let point = tx.savepoint().map_err(sql_error)?;
                point
                    .execute("INSERT INTO meta VALUES('rollback','savepoint')", [])
                    .map_err(sql_error)?;
            }
            tx.execute("INSERT INTO meta VALUES('checkpoint','ok')", [])
                .map_err(sql_error)?;
            Ok(())
        })
        .unwrap();
    running.recv().unwrap();
    let second = s.inspect(Store::Coordinator).unwrap();
    assert_eq!(s.watermark().err().unwrap().code, ErrorCode::RateLimited);
    release.send(()).unwrap();
    first.wait().unwrap();
    second.wait().unwrap();
    assert_eq!(
        s.read(Store::Coordinator, |c| c
            .query_row("SELECT count(*) FROM meta WHERE key='rollback'", [], |r| {
                r.get::<_, u64>(0)
            })
            .map_err(sql_error))
            .unwrap()
            .wait()
            .unwrap(),
        0
    );
    // Use SQLite itself for SQLITE_BUSY and SQLITE_FULL. No timing injection
    // or artificially small filesystem volume is required.
    let location = temp.path().join("conditions.sqlite");
    let earlier = Connection::open(&location).unwrap();
    earlier
        .execute_batch("CREATE TABLE test(payload BLOB); BEGIN IMMEDIATE;")
        .unwrap();
    let mut contender = Connection::open(&location).unwrap();
    contender.busy_timeout(Duration::from_millis(1)).unwrap();
    let err = write_transaction(
        &mut contender,
        Duration::from_millis(12),
        |_| -> Result<()> { panic!("cannot run while busy") },
    )
    .unwrap_err();
    assert!(err.message.contains("Some(5)"));
    earlier.execute_batch("ROLLBACK;").unwrap();
    contender.execute_batch("PRAGMA max_page_count=2;").unwrap();
    let result = write_transaction(&mut contender, Duration::ZERO, |tx| {
        tx.execute("INSERT INTO test VALUES(zeroblob(262144))", [])
            .map_err(sql_error)
    });
    assert_eq!(result.unwrap_err().code, ErrorCode::DiskSpace);
}

#[test]
fn step_replay_and_quota() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let storage = start(&profile(temp.path()));
    storage
        .transaction(Store::StepOutbox, |tx| {
            let id: AssignmentId = "task-a".parse()?;
            for step in [3, 1, 2, 1] {
                StepOutbox::add(
                    tx,
                    &id,
                    &json!({"step":step,"supervised_tokens":4,"loss":0.25}),
                )?;
            }
            let original = StepOutbox::batch(tx, &id)?;
            let observed: Vec<u64> = original
                .iter()
                .map(|x| {
                    serde_json::from_str::<serde_json::Value>(x).unwrap()["step"]
                        .as_u64()
                        .unwrap()
                })
                .collect();
            assert_eq!(observed, vec![1, 2, 3]);
            assert_eq!(StepOutbox::ack(tx, &id, &original[..2], &[2, 3])?, 1);
            assert_eq!(StepOutbox::ack(tx, &id, &original[..2], &[2, 3])?, 0);
            assert_eq!(StepOutbox::batch(tx, &id)?.len(), 2);
            Ok(())
        })
        .unwrap()
        .wait()
        .unwrap();
    storage
        .transaction(Store::StoragePeer, |tx| {
            let key = sha256(b"first");
            let at = timestamp(20_000);
            assert_eq!(account_traffic(tx, key, 9, at, 10)?.consumed, 9);
            assert!(account_traffic(tx, key, 9, at, 10)?.duplicate);
            assert_eq!(
                account_traffic(tx, sha256(b"second"), 2, at, 10)
                    .unwrap_err()
                    .code,
                ErrorCode::TrafficCap
            );
            assert_eq!(
                account_traffic(tx, sha256(b"third"), 2, timestamp(86_400_000), 10)?.consumed,
                2
            );
            assert_eq!(
                account_traffic(tx, sha256(b"rollback"), 1, at, 10)
                    .unwrap_err()
                    .code,
                ErrorCode::ClockSkew
            );
            Ok(())
        })
        .unwrap()
        .wait()
        .unwrap();
}

#[test]
fn cas_no_clobber_and_fail_closed_on_corruption_and_io() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let cas = Arc::new(Cas::open(temp.path()).unwrap());
    let data = b"candidate".to_vec();
    let artifact = Artifact {
        sha256: sha256(&data),
        bytes: data.len() as u64,
    };
    let ready = Arc::new(Barrier::new(2));
    let children = std::array::from_fn::<_, 2, _>(|_| {
        let (cas, data, ready) = (cas.clone(), data.clone(), ready.clone());
        std::thread::spawn(move || {
            ready.wait();
            cas.publish(artifact, Bytes::new(data)).unwrap()
        })
    });
    assert_eq!(
        children
            .into_iter()
            .map(|j| j.join().unwrap())
            .filter(|x| *x)
            .count(),
        1
    );
    assert_eq!(
        cas.inspect(&Default::default()).unwrap().orphans,
        vec![artifact.sha256]
    );
    let name = artifact.sha256.to_string();
    let file = temp.path().join(&name[..2]).join(&name);
    std::fs::write(file, b"corrupted").unwrap();
    assert_eq!(
        cas.open_verified(artifact).unwrap_err().code,
        ErrorCode::HashMismatch
    );
    assert_eq!(
        cas.publish(artifact, Bytes::new(data)).unwrap_err().code,
        ErrorCode::HashMismatch
    );
    struct Broken;
    impl io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::StorageFull))
        }
    }
    assert_eq!(
        cas.publish(artifact, Broken).unwrap_err().code,
        ErrorCode::DiskSpace
    );
}

#[test]
fn streamed_transfer_verifies_existing_parts_after_reopen() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let content = vec![0x75; 3 * 256 * 1024 + 17];
    let layout = StreamLayout {
        sha256: sha256(&content),
        bytes: content.len() as u64,
        chunk_bytes: 256 * 1024,
        parts: content
            .chunks(256 * 1024)
            .map(|b| Artifact {
                sha256: sha256(b),
                bytes: b.len() as u64,
            })
            .collect(),
    };
    let interrupted = StreamStore::open(temp.path(), layout.bytes)
        .unwrap()
        .receive(&layout, |i, _| {
            if i == 2 {
                Err(err(ErrorCode::Stopped, "simulated disconnect"))
            } else {
                Ok(content.chunks(256 * 1024).nth(i).unwrap().to_vec())
            }
        });
    assert_eq!(interrupted.unwrap_err().code, ErrorCode::Stopped);
    use std::io::Write;
    let partial = temp.path().join(format!("{}.partial", layout.sha256));
    std::fs::OpenOptions::new()
        .write(true)
        .open(partial)
        .unwrap()
        .write_all(&[0])
        .unwrap();
    let store = StreamStore::open(temp.path(), layout.bytes).unwrap();
    let received = store
        .receive(&layout, |i, _| {
            Ok(content.chunks(256 * 1024).nth(i).unwrap().to_vec())
        })
        .unwrap();
    assert_eq!((received.reused, received.received), (1, 3));
    assert_eq!(received.wire_bytes, layout.bytes - 256 * 1024);
    assert_eq!(
        store
            .receive(&layout, |_, _| panic!("should not download a duplicate"))
            .unwrap()
            .wire_bytes,
        0
    );
}

#[test]
fn staged_async_receiver_resumes_only_the_durable_group() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    const CHUNK: usize = 256 * 1024;
    let blocks: Vec<_> = (0..6).map(|n| vec![n; CHUNK]).collect();
    let content = blocks.concat();
    let layout = StreamLayout {
        sha256: sha256(&content),
        bytes: content.len() as u64,
        chunk_bytes: CHUNK as u64,
        parts: blocks
            .iter()
            .map(|bytes| Artifact {
                sha256: sha256(bytes),
                bytes: CHUNK as u64,
            })
            .collect(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let capacity = layout.bytes;
    let open = || Arc::new(StreamStore::open_staging(temp.path(), capacity).unwrap());
    runtime.block_on(async {
        let result = open()
            .receive_async(
                layout.clone(),
                || 4,
                |index, _| {
                    std::future::ready(if index == 5 {
                        Err(err(ErrorCode::Stopped, "controlled cancellation"))
                    } else {
                        Ok(blocks[index].clone())
                    })
                },
            )
            .await;
        assert_eq!(result.unwrap_err().code, ErrorCode::Stopped);
        assert!(!temp.path().join(layout.sha256.to_string()).exists());
        let journal = std::fs::read(temp.path().join(format!("{}.json", layout.sha256))).unwrap();
        let journal: serde_json::Value = serde_json::from_slice(&journal).unwrap();
        assert_eq!(journal["received"], json!([0, 1, 2, 3]));
        let mut requested = Vec::new();
        let (receipt, mut file) = open()
            .receive_async::<KvalahError, _, _>(
                layout,
                || 1,
                |index, _| {
                    requested.push(index);
                    std::future::ready(Ok(blocks[index].clone()))
                },
            )
            .await
            .unwrap();
        assert_eq!(requested, [4, 5]);
        assert_eq!((receipt.reused, receipt.received), (4, 2));
        use std::io::Read;
        let mut result = Vec::new();
        file.read_to_end(&mut result).unwrap();
        assert_eq!(result, content);
    });
}

#[test]
fn storage_budget_is_checked_against_verified_missing_parts() {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let temp = kvalah_platform::private_tempdir().unwrap();
            const CHUNK: usize = 512 << 10;
            let data = [vec![1; CHUNK], vec![2; CHUNK], vec![3; CHUNK]].concat();
            let layout = StreamLayout::index_preferred(
                &mut std::io::Cursor::new(&data),
                data.len() as u64,
                CHUNK as u64,
            )
            .unwrap();
            let open = || Arc::new(StreamStore::open_staging(temp.path(), layout.bytes).unwrap());
            let cap = || err(ErrorCode::TrafficCap, "synthetic quota reached");
            let calls = std::sync::Mutex::new(Vec::new());
            let fetch = |index, _: Artifact| {
                calls.lock().unwrap().push(index);
                std::future::ready(Ok::<_, kvalah_core::KvalahError>(
                    data.chunks(CHUNK).nth(index).unwrap().to_vec(),
                ))
            };
            let rejected = open()
                .receive_async_observed(
                    layout.clone(),
                    fetch,
                    |_| {},
                    |required| {
                        assert_eq!(required, layout.bytes);
                        Err(cap())
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(rejected.code, ErrorCode::TrafficCap);
            assert!(calls.lock().unwrap().is_empty());

            // Spend the budget concurrently after admission and stop the next fetch.
            let interrupted = open()
                .receive_async_observed(
                    layout.clone(),
                    |index, part| {
                        std::future::ready(if index == 0 {
                            Ok(data[..part.bytes as usize].to_vec())
                        } else {
                            Err(cap())
                        })
                    },
                    |_| {},
                    |required| {
                        assert_eq!(required, layout.bytes);
                        Ok(())
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(interrupted.code, ErrorCode::TrafficCap);

            let (receipt, _) = open()
                .receive_async_observed(
                    layout.clone(),
                    fetch,
                    |_| {},
                    |required| {
                        assert_eq!(required, 2 * CHUNK as u64);
                        Ok(())
                    },
                )
                .await
                .unwrap();
            assert_eq!(*calls.lock().unwrap(), [1, 2]);
            assert_eq!(receipt.reused, 1);
            assert_eq!(receipt.wire_bytes, 2 * CHUNK as u64);
            let (replay, _) = open()
                .receive_async_observed(
                    layout,
                    fetch,
                    |_| {},
                    |required| {
                        assert_eq!(required, 0);
                        Ok(())
                    },
                )
                .await
                .unwrap();
            assert_eq!(replay.wire_bytes, 0);
            assert_eq!(*calls.lock().unwrap(), [1, 2]);
        });
}

#[test]
fn staging_protects_other_layouts_and_resumes_after_quota_rejection() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    const PART: u64 = 256 << 10;
    let pair = |byte| {
        let data = vec![byte; 2 * PART as usize];
        let index = |chunk| {
            StreamLayout::index_with_parts(&mut std::io::Cursor::new(&data), 2 * PART, chunk)
                .unwrap()
        };
        let small = index(PART);
        assert_eq!(small.sha256, index(2 * PART).sha256);
        (small, data)
    };
    let (a, data_a) = pair(1);
    let (b, data_b) = pair(2);
    let (c, _) = pair(3);
    let store = StreamStore::open_staging(temp.path(), 4 * PART).unwrap();
    let failure = store
        .receive(&a, |index, _| {
            if index == 0 {
                Ok(data_a[..PART as usize].to_owned())
            } else {
                Err(err(ErrorCode::Stopped, "test disconnection"))
            }
        })
        .unwrap_err();
    assert_eq!(failure.code, ErrorCode::Stopped);
    store
        .receive(&b, |_, _| Ok(data_b[..PART as usize].to_owned()))
        .unwrap();
    assert_eq!(
        store
            .receive(&c, |_, _| panic!("must fail before fetch"))
            .unwrap_err()
            .code,
        ErrorCode::DiskSpace
    );
    let store = StreamStore::open_staging(temp.path(), 4 * PART).unwrap();
    let receipt = store
        .receive(&a, |index, _| {
            assert_eq!(index, 1, "the first durable part must not be requested");
            Ok(data_a[PART as usize..].to_owned())
        })
        .unwrap();
    assert_eq!(receipt.reused, 1);
    assert!(store.contents(&b).is_ok());
}

#[test]
fn cache_collection_respects_open_verified_readers_and_explicit_retirement() {
    const BYTES: u64 = 256 << 10;
    let temp = kvalah_platform::private_tempdir().unwrap();
    let file = |value| {
        let data = vec![value; BYTES as usize];
        let layout =
            StreamLayout::index_with_parts(&mut std::io::Cursor::new(&data), BYTES, BYTES).unwrap();
        (layout, data)
    };
    let (a, first) = file(1);
    let (b, second) = file(2);
    let cache = StreamStore::open_staging(temp.path(), BYTES).unwrap();
    cache.receive(&a, |_, _| Ok(first.clone())).unwrap();
    let deny = |cache: &StreamStore| {
        assert_eq!(
            cache
                .receive(&b, |_, _| panic!("cannot reserve under pressure"))
                .unwrap_err()
                .code,
            ErrorCode::DiskSpace
        );
    };
    deny(&cache);
    let mut reader = cache.contents(&a).unwrap();
    cache.retire(&a).unwrap();
    let reopened = StreamStore::open_staging(temp.path(), BYTES).unwrap();
    deny(&reopened);
    let mut data = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut data).unwrap();
    assert_eq!(data, first);
    drop(reader);
    reopened.receive(&b, |_, _| Ok(second.clone())).unwrap();
    assert_eq!(reopened.contents(&a).unwrap_err().code, ErrorCode::NotFound);
    assert!(reopened.contents(&b).is_ok());
}

#[test]
fn published_artifact_finishes_interrupted_cleanup_and_remains_protected_while_open() {
    const PART: u64 = 256 << 10;
    let temp = kvalah_platform::private_tempdir().unwrap();
    let first = vec![1; PART as usize];
    let second = vec![2; PART as usize];
    let index = |data: &[u8]| {
        StreamLayout::index_with_parts(&mut std::io::Cursor::new(data), PART, PART).unwrap()
    };
    let a = index(&first);
    let b = index(&second);
    let cache = StreamStore::open_staging(temp.path(), PART).unwrap();
    cache.receive(&a, |_, _| Ok(first.clone())).unwrap();
    let mut reader = cache.contents(&a).unwrap();
    let complete = temp.path().join(a.sha256.to_string());
    let partial = temp.path().join(format!("{}.partial", a.sha256));
    let journal = temp.path().join(format!("{}.json", a.sha256));
    let ledger = serde_json::json!({"bytes": PART, "chunk_bytes": PART, "received": [0]});
    std::fs::hard_link(&complete, &partial).unwrap();
    std::fs::write(&journal, ledger.to_string()).unwrap();

    let reopened = StreamStore::open_staging(temp.path(), PART).unwrap();
    let receipt = reopened
        .receive(&a, |_, _| {
            panic!("a published part must not be redownloaded")
        })
        .unwrap();
    assert_eq!(
        (receipt.reused, receipt.received, receipt.wire_bytes),
        (1, 0, 0)
    );
    assert!(!partial.exists());
    assert!(!journal.exists());

    // The process can also stop after removing the staging link.
    std::fs::write(&journal, ledger.to_string()).unwrap();
    drop(reopened.contents(&a).unwrap());
    assert!(!journal.exists());
    reopened.retire(&a).unwrap();
    assert_eq!(
        reopened
            .receive(&b, |_, _| panic!(
                "an open reader protects the published artifact"
            ))
            .unwrap_err()
            .code,
        ErrorCode::DiskSpace
    );
    let mut read = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut read).unwrap();
    assert_eq!(read, first);
    drop(reader);
    reopened.receive(&b, |_, _| Ok(second.clone())).unwrap();
    assert_eq!(reopened.contents(&a).unwrap_err().code, ErrorCode::NotFound);
}

#[test]
fn an_unverified_published_file_does_not_discard_recovery_state() {
    const PART: u64 = 256 << 10;
    let temp = kvalah_platform::private_tempdir().unwrap();
    let data = vec![1; PART as usize];
    let layout =
        StreamLayout::index_with_parts(&mut std::io::Cursor::new(&data), PART, PART).unwrap();
    let store = StreamStore::open_staging(temp.path(), PART).unwrap();
    store.receive(&layout, |_, _| Ok(data.clone())).unwrap();
    let complete = temp.path().join(layout.sha256.to_string());
    let partial = temp.path().join(format!("{}.partial", layout.sha256));
    let journal = temp.path().join(format!("{}.json", layout.sha256));
    std::fs::write(&complete, vec![2; PART as usize]).unwrap();
    std::fs::write(&partial, &data).unwrap();
    let ledger = serde_json::json!({"bytes": PART, "chunk_bytes": PART, "received": [0]});
    std::fs::write(&journal, ledger.to_string()).unwrap();
    assert_eq!(
        store.contents(&layout).unwrap_err().code,
        ErrorCode::HashMismatch
    );
    assert_eq!(
        store
            .receive(&layout, |_, _| panic!(
                "a bad final digest must be reported"
            ))
            .unwrap_err()
            .code,
        ErrorCode::HashMismatch
    );
    assert_eq!(std::fs::read(&partial).unwrap(), data);
    assert_eq!(
        std::fs::read_to_string(&journal).unwrap(),
        ledger.to_string()
    );
}

#[test]
fn a_finer_signed_layout_reuses_only_durable_ranges_after_restart() {
    const PART: u64 = 256 << 10;
    let temp = kvalah_platform::private_tempdir().unwrap();
    let input: Vec<u8> = (0..4 * PART).map(|i| (i / PART) as u8).collect();
    let index = |part| {
        StreamLayout::index_with_parts(&mut std::io::Cursor::new(&input), 4 * PART, part).unwrap()
    };
    let older = index(PART * 2);
    let fine = index(PART);
    assert_eq!(older.sha256, fine.sha256);
    let old = StreamStore::open_staging(temp.path(), 4 * PART).unwrap();
    assert_eq!(
        old.receive(&older, |slot, _| {
            if slot == 0 {
                Ok(input[..(PART * 2) as usize].to_vec())
            } else {
                Err(err(ErrorCode::Stopped, "controlled disconnect"))
            }
        })
        .unwrap_err()
        .code,
        ErrorCode::Stopped
    );
    drop(old);
    let resumed = StreamStore::open_staging(temp.path(), 4 * PART).unwrap();
    let mut requested = Vec::new();
    let got = resumed
        .receive(&fine, |slot, _| {
            requested.push(slot);
            Ok(input[slot * PART as usize..(slot + 1) * PART as usize].to_vec())
        })
        .unwrap();
    assert_eq!(requested, [2, 3]);
    assert_eq!(got.reused, 2);
}

#[test]
fn staged_receive_and_recovery_count_beyond_128_parts() {
    const PART: usize = 256 << 10;
    const PARTS: usize = 129;
    const DURABLE: usize = 73;
    let temp = kvalah_platform::private_tempdir().unwrap();
    let input: Vec<u8> = (0..(PART * (PARTS - 1) + 1))
        .map(|offset| (offset / PART) as u8)
        .collect();
    let bytes = input.len() as u64;
    let layout =
        StreamLayout::index_with_parts(&mut std::io::Cursor::new(&input), bytes, PART as u64)
            .unwrap();
    assert_eq!(layout.parts.len(), PARTS);
    let fetch = |index, part: Artifact| input[index * PART..][..part.bytes as usize].to_vec();
    let store = StreamStore::open_staging(temp.path(), bytes).unwrap();
    let error = store
        .receive(&layout, |index, part| {
            if index == DURABLE {
                return Err(err(ErrorCode::Stopped, "test disconnection"));
            }
            Ok(fetch(index, part))
        })
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Stopped);
    drop(store);

    let store = StreamStore::open_staging(temp.path(), bytes).unwrap();
    let mut requested = Vec::new();
    let receipt = store
        .receive(&layout, |index, part| {
            requested.push(index);
            Ok(fetch(index, part))
        })
        .unwrap();
    assert_eq!(requested, (DURABLE..PARTS).collect::<Vec<_>>());
    assert_eq!(receipt.received, PARTS - DURABLE);
    assert_eq!(receipt.reused, DURABLE);
    assert_eq!(receipt.wire_bytes, bytes - (DURABLE * PART) as u64);
    assert!(store.contents(&layout).is_ok());
}

#[cfg(unix)]
#[test]
fn cas_refuses_bucket_symlinks() {
    let root = kvalah_platform::private_tempdir().unwrap();
    let external = kvalah_platform::private_tempdir().unwrap();
    let cas = Cas::open(root.path()).unwrap();
    let artifact = Artifact {
        sha256: sha256(b"x"),
        bytes: 1,
    };
    let name = artifact.sha256.to_string();
    std::os::unix::fs::symlink(external.path(), root.path().join(&name[..2])).unwrap();
    assert!(cas.publish(artifact, Bytes::new(b"x")).is_err());
    assert_eq!(std::fs::read_dir(external.path()).unwrap().count(), 0);
}

#[cfg(windows)]
#[test]
fn cas_refuses_bucket_junctions() {
    let root = kvalah_platform::private_tempdir().unwrap();
    let external = kvalah_platform::private_tempdir().unwrap();
    let cas = Cas::open(root.path()).unwrap();
    let artifact = Artifact {
        sha256: sha256(b"x"),
        bytes: 1,
    };
    let name = artifact.sha256.to_string();
    let link = root.path().join(&name[..2]);
    // This narrowly scoped constant shell command creates only a temporary
    // junction under test-owned paths. No untrusted path is accepted.
    let status = std::process::Command::new("cmd")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&link)
        .arg(external.path())
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(cas.publish(artifact, Bytes::new(b"x")).is_err());
    assert_eq!(std::fs::read_dir(external.path()).unwrap().count(), 0);
    std::fs::remove_dir(&link).unwrap();
}

#[test]
fn loom_fence_generation_serializes_claim_and_close() {
    loom::model(|| {
        let state = loom::sync::Arc::new(loom::sync::Mutex::new((1, 0u32)));
        let a = state.clone();
        let first = loom::thread::spawn(move || {
            let mut state = a.lock().unwrap();
            if state.0 == 1 {
                state.1 += 1;
            }
        });
        let b = state.clone();
        let close = loom::thread::spawn(move || {
            b.lock().unwrap().0 = 2;
        });
        first.join().unwrap();
        close.join().unwrap();
        assert_eq!(state.lock().unwrap().0, 2);
        assert!(state.lock().unwrap().1 <= 1);
    });
}

proptest::proptest! {
    #[test]
    fn chunk_ranges_partition_bytes(total in 1u64..8*1024*1024, factor in 0u32..5) {
        let layout=ChunkPlan{artifact:Artifact{sha256:sha256(b"seed"),bytes:total},chunk_bytes:(256u64<<10)<<factor};
        let count=layout.count().unwrap();
        let actual=(0..count).map(|idx|layout.part_length(idx).unwrap()).sum::<u64>();
        proptest::prop_assert_eq!(actual,total);
        proptest::prop_assert!(layout.part_length(count).is_err());
    }
}
#[cfg(windows)]
#[test]
fn windows_atomic_rename_under_open_target() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = kvalah_platform::private_tempdir().unwrap();
    let directory = crate::files::root(root.path()).unwrap();
    std::fs::write(root.path().join("target"), b"previous").unwrap();
    std::fs::write(root.path().join("staged"), b"next").unwrap();
    let mut held = Some(
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(root.path().join("target"))
            .unwrap(),
    );
    let failed = directory
        .rename("staged", &directory, "target")
        .unwrap_err();
    eprintln!(
        "confined Windows rename kind={:?}, code={:?}",
        failed.kind(),
        failed.raw_os_error()
    );
    assert_eq!(
        std::fs::read(root.path().join("target")).unwrap(),
        b"previous"
    );
    let mut retries = 0;
    crate::files::replace_retrying(&directory, "target", b"next", || {
        retries += 1;
        drop(held.take());
        Ok(())
    })
    .unwrap();
    assert_eq!(retries, 1);
    assert_eq!(std::fs::read(root.path().join("target")).unwrap(), b"next");

    let mut held = Some(
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(root.path().join("target"))
            .unwrap(),
    );
    let protected = crate::files::replace_retrying(&directory, "target", b"stale", || {
        drop(held.take());
        std::fs::write(root.path().join("target"), b"newer").unwrap();
        Err(crate::err(
            ErrorCode::Conflict,
            "revalidation refused changed contents",
        ))
    });
    assert_eq!(protected.unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(std::fs::read(root.path().join("target")).unwrap(), b"newer");
    assert!(
        !Directory::open(root.path())
            .unwrap()
            .entries()
            .unwrap()
            .iter()
            .any(|(name, _)| name.starts_with("writing-"))
    );
}
