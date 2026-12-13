use super::*;
use bytes::Bytes;
use ed25519_dalek::pkcs8::EncodePrivateKey;
use http::{Request, StatusCode};
use kvalah_storage::Backend;

pub(super) fn identity() -> LabIdentity {
    let pair = SigningKey::from_bytes(&[17; 32]);
    let seed = pair.to_pkcs8_der().unwrap();
    LabIdentity::from_pkcs8(
        "proj-000000000001".into(),
        &STANDARD.encode(seed.as_bytes()),
    )
    .unwrap()
}

#[tokio::test]
async fn storage_renewal_fences_expires_and_preserves_the_assigned_geometry() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use http::HeaderMap;
    use kvalah_core::{AssignmentId, DeviceId};
    use kvalah_storage::delivery::Window;
    use serde_json::json;
    use std::{fs::File, sync::atomic::AtomicU64};

    let temp = kvalah_platform::private_tempdir().unwrap();
    let profile = Profile::create(&temp.path().join("storage"), Backend::Rust).unwrap();
    let clock = Arc::new(AtomicU64::new(500_000));
    let main_clock = clock.clone();
    let app = Coordinator::open(
        profile,
        identity(),
        Arc::new(move || main_clock.load(Ordering::Acquire)),
    )
    .await
    .unwrap();
    app.storage_delivery.bind(sha256(b"fixture tls"), None);
    let device: DeviceId = format!("dev-{}", "21".repeat(16)).parse().unwrap();
    let other: DeviceId = format!("dev-{}", "22".repeat(16)).parse().unwrap();
    let owner = device.clone();
    let ro_key = identity().public;
    app.write(move |tx| {
        tx.execute(
            "INSERT INTO devices(id,public_key,alias,state,created_at) VALUES (?,?,?,'active',0)",
            params![owner.as_str(), ro_key, "storage-test"],
        )
        .map_err(sql_error)?;
        Ok(())
    })
    .await
    .unwrap();
    let path = temp.path().join("synthetic-source");
    std::fs::write(&path, vec![8; (4 << 20) + 1]).unwrap();
    let coarse = app
        .publish_storage(File::open(&path).unwrap(), 4 << 20)
        .await
        .unwrap();
    let fine = app
        .publish_storage(File::open(&path).unwrap(), 512 << 10)
        .await
        .unwrap();
    assert_eq!(coarse["artifact"], fine["artifact"]);
    assert_ne!(coarse["layout"], fine["layout"]);
    let queued = app
        .enqueue_storage(
            device.clone(),
            fine["artifact"].as_str().unwrap().parse().unwrap(),
            fine["layout"].as_str().unwrap().parse().unwrap(),
            Window {
                grant_ms: 3000,
                lease_ms: 5000,
                job_ms: 30_000,
            },
        )
        .await
        .unwrap();
    let id: AssignmentId = queued["id"].as_str().unwrap().parse().unwrap();
    let session = app.new_session(device.clone()).await.unwrap()["session_id"].clone();
    let heartbeat = |session: &Value| {
        json!({"session_id":session,"capabilities":{"storage_delivery_v1":true},
            "metrics":{"traffic_remaining":32 << 20}})
    };
    let body = |session: &Value| json!({"session_id":session,"generation":1});
    assert_eq!(
        app.claim_storage(device.clone(), body(&session))
            .await
            .unwrap_err()
            .code,
        ErrorCode::ForbiddenScope
    );
    app.heartbeat(
        device.clone(),
        json!({"session_id":session,"capabilities":{"storage_delivery_v1":true}}),
        clock.load(Ordering::Acquire),
    )
    .await
    .unwrap();
    let unmeasured = app
        .claim_storage(device.clone(), body(&session))
        .await
        .unwrap();
    assert_eq!(unmeasured["task"], Value::Null);
    assert_eq!(unmeasured["admission"]["reason"], "STALE");
    assert_eq!(
        app.storage_status(id.clone()).await.unwrap()["state"],
        "pending"
    );
    app.heartbeat(
        device.clone(),
        heartbeat(&session),
        clock.load(Ordering::Acquire),
    )
    .await
    .unwrap();
    let first = app
        .claim_storage(device.clone(), body(&session))
        .await
        .unwrap();
    assert_eq!(
        first["task"]["manifest"]["payload"]["layout"]["chunk_bytes"],
        512 << 10
    );
    assert_eq!(
        first["task"]["manifest"]["payload"]["first_lease_expires"],
        505_000
    );
    let header = |grant: &Value| {
        let mut fields = HeaderMap::new();
        fields.insert(
            "x-kc-storage-grant",
            URL_SAFE_NO_PAD
                .encode(canonical(grant).unwrap())
                .parse()
                .unwrap(),
        );
        fields
    };
    let old = header(&first["grant"]);
    assert_eq!(
        app.read_storage_part(device.clone(), id.clone(), 0, &old)
            .await
            .unwrap()
            .body()
            .len(),
        512 << 10
    );
    assert_eq!(
        app.read_storage_part(other, id.clone(), 0, &old)
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotOwner
    );
    clock.store(502_000, Ordering::Release);
    let next = app
        .renew_storage(device.clone(), id.clone(), body(&session))
        .await
        .unwrap();
    assert_eq!(next["grant"]["manifest"]["payload"]["sequence"], 2);
    clock.store(503_501, Ordering::Release);
    assert_eq!(
        app.read_storage_part(device.clone(), id.clone(), 0, &old)
            .await
            .unwrap_err()
            .code,
        ErrorCode::LeaseExpired
    );
    let next = app
        .renew_storage(device.clone(), id.clone(), body(&session))
        .await
        .unwrap();
    let current = header(&next["grant"]);
    clock.store(505_101, Ordering::Release);
    assert!(
        app.read_storage_part(device.clone(), id.clone(), 0, &current)
            .await
            .is_ok()
    );
    let replacement = app.new_session(device.clone()).await.unwrap()["session_id"].clone();
    assert_eq!(
        app.read_storage_part(device.clone(), id.clone(), 0, &current)
            .await
            .unwrap_err()
            .code,
        ErrorCode::SessionSuperseded
    );
    app.heartbeat(
        device.clone(),
        heartbeat(&replacement),
        clock.load(Ordering::Acquire),
    )
    .await
    .unwrap();
    assert_eq!(
        app.renew_storage(device.clone(), id.clone(), body(&replacement))
            .await
            .unwrap_err()
            .code,
        ErrorCode::SessionSuperseded
    );
    let rebound = app
        .claim_storage(device.clone(), body(&replacement))
        .await
        .unwrap();
    assert_eq!(
        first["task"], rebound["task"],
        "the original assignment remains immutable"
    );
    assert_eq!(rebound["grant"]["manifest"]["payload"]["generation"], 2);
    let fenced = header(&rebound["grant"]);
    assert!(
        app.read_storage_part(device.clone(), id.clone(), 0, &fenced)
            .await
            .is_ok()
    );
    clock.store(510_102, Ordering::Release);
    assert_eq!(
        app.storage_status(id.clone()).await.unwrap()["state"],
        "paused"
    );
    assert_eq!(
        app.read_storage_part(device.clone(), id.clone(), 0, &fenced)
            .await
            .unwrap_err()
            .code,
        ErrorCode::LeaseExpired
    );
    assert!(
        app.claim_storage(device.clone(), body(&replacement))
            .await
            .unwrap()["task"]
            .is_null()
    );
    let insufficient = app
        .claim_storage(
            device.clone(),
            json!({
                "session_id":replacement,"rearm":true,"payload_buffer_limit_bytes":9 << 20
            }),
        )
        .await
        .unwrap();
    assert!(insufficient["task"].is_null());
    assert_eq!(
        insufficient["admission"]["reason"],
        "STORAGE_PAYLOAD_MEMORY"
    );
    let rearm = app
        .claim_storage(
            device.clone(),
            json!({
                "session_id":replacement,"rearm":true,"payload_buffer_limit_bytes":10 << 20
            }),
        )
        .await
        .unwrap();
    assert_eq!(rearm["task"], first["task"]);
    assert_eq!(rearm["rearmed"], true);
    assert_eq!(rearm["grant"]["manifest"]["payload"]["generation"], 3);
    assert_eq!(app.finish_storage(device.clone(), id.clone(), json!({
        "session_id":replacement,"generation":2,"layout":fine["layout"],"artifact":fine["artifact"],
        "bytes":fine["bytes"]
    })).await.unwrap_err().code, ErrorCode::SessionSuperseded);
    let current = header(&rearm["grant"]);
    assert!(
        app.read_storage_part(device.clone(), id.clone(), 0, &current)
            .await
            .is_ok()
    );
    app.cancel_storage(id.clone()).await.unwrap();
    assert_eq!(
        app.read_storage_part(device.clone(), id.clone(), 0, &current)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Stopped
    );
    assert_eq!(
        app.renew_storage(device.clone(), id.clone(), body(&replacement))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Stopped
    );
    app.revoke_device(device.clone()).await.unwrap();
    assert_eq!(
        app.claim_storage(device, body(&replacement))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Revoked
    );
}

#[tokio::test]
async fn authority_writer_recovers_after_failed_transaction_and_stops_cleanly() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let profile = Profile::create(&temp.path().join("isolated"), Backend::Rust).unwrap();
    let app = Coordinator::open(profile.clone(), identity(), Arc::new(|| 100_000))
        .await
        .unwrap();
    assert!(app.ready());
    let rival = Coordinator::open(profile, identity(), Arc::new(|| 100_000)).await;
    assert_eq!(rival.err().unwrap().code, ErrorCode::Conflict);
    app.write(|tx| {
        let pages: u32 = tx
            .pragma_query_value(None, "page_count", |r| r.get(0))
            .map_err(sql_error)?;
        tx.pragma_update(None, "max_page_count", pages)
            .map_err(sql_error)?;
        Ok(())
    })
    .await
    .unwrap();
    let fault = app.write(|tx| {
        tx.execute("INSERT INTO audit_log(ts,actor,action,details) VALUES(1,'admin','full-test',zeroblob(1048576))", [])
            .map_err(sql_error)?;
        Ok(())
    }).await.unwrap_err();
    assert_eq!(fault.code, ErrorCode::DiskSpace);
    let records: u64 = app
        .read(|tx| {
            tx.query_row(
                "SELECT COUNT(*) FROM audit_log WHERE action='full-test'",
                [],
                |r| r.get(0),
            )
            .map_err(sql_error)
        })
        .await
        .unwrap();
    assert_eq!(records, 0);
    app.stop();
    let ready = app
        .handle(Request::get("/v2/health/ready").body(Bytes::new()).unwrap())
        .await;
    assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
    let live = app
        .handle(Request::get("/v2/health/live").body(Bytes::new()).unwrap())
        .await;
    assert_eq!(live.status(), StatusCode::OK);
    let pairing = app
        .handle(Request::post("/v2/pair/start").body(Bytes::new()).unwrap())
        .await;
    assert_eq!(pairing.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn laboratory_decoder_bounds_its_scopes() {
    use api::{Route, route};
    use http::Method;
    assert_eq!(
        route(&Method::PUT, "/v2/updates/upd-1/parts/1"),
        Route::Part("upd-1", 1)
    );
    assert_eq!(
        route(&Method::POST, "/v2/fusion/evaluation/claim"),
        Route::EvaluationClaim
    );
    assert_eq!(
        route(&Method::POST, "/v2/tasks/task-a/renew/"),
        Route::Unknown
    );
    assert_eq!(
        api::parse_body(b"[]").unwrap_err().code,
        ErrorCode::InvalidSchema
    );
}

#[tokio::test]
async fn storage_peer_pins_the_parent_part_and_replays_no_traffic_after_restart() {
    use crate::peer::{Registration, StoragePeer};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use kvalah_core::{DeviceId, Sha256Digest};
    use kvalah_security::Kc2Request;
    use kvalah_storage::StreamLayout;
    use serde_json::json;
    use std::{io::Cursor, sync::atomic::AtomicU64};

    let temp = kvalah_platform::private_tempdir().unwrap();
    let profile = Profile::create(&temp.path().join("peer"), Backend::Rust).unwrap();
    let signer = identity();
    let seed = SigningKey::from_bytes(&[18; 32]).to_pkcs8_der().unwrap();
    let worker = LabIdentity::from_pkcs8(
        "proj-000000000001".into(),
        &STANDARD.encode(seed.as_bytes()),
    )
    .unwrap();
    let id: DeviceId = format!("dev-{}", "91".repeat(16)).parse().unwrap();
    let authority = PublicIdentity::from_spki_b64(&signer.public).unwrap();
    let bytes = b"test-only checkpoint fixture".to_vec();
    let layout = StreamLayout::index(&mut Cursor::new(&bytes), 8192).unwrap();
    let registration = Registration {
        id: "replay-fixture".into(),
        endpoint: "https://127.0.0.1:4000".into(),
        fingerprint: ["AA"; 32].join(":"),
        artifacts: vec![layout.sha256],
        layout_digests: Default::default(),
    };
    let clock = Arc::new(AtomicU64::new(500_000));
    let now: Clock = {
        let clock = clock.clone();
        Arc::new(move || clock.load(Ordering::Acquire))
    };
    let reactor = |profile| {
        StoragePeer::open(
            profile,
            registration.clone(),
            authority.clone(),
            true,
            bytes.len() as u64,
            now.clone(),
        )
    };
    let peer = reactor(profile.clone()).await.unwrap();
    let envelope = signer.sign_replica(&layout).unwrap();
    assert_eq!(
        peer.replicate(&envelope, Cursor::new(bytes.clone()))
            .await
            .unwrap(),
        layout.sha256
    );
    let alt: Sha256Digest = sha256(b"outside replica scope");
    let m = json!({"format":"kvalah-expert-fusion/v1","kind":"worker-task","device":id,
        "id":"a9999999-0000-4000-a000-000000000001","expires":560_000,"parent":layout.sha256,
        "artifacts":[{"kind":"expert","sha256":layout.sha256},{"kind":"train","sha256":alt}]});
    let signed = json!({"manifest":m,"signature":signer.sign(&m).unwrap()});
    let result = signer
        .storage_sources(
            vec![registration.clone()],
            &signed,
            &id,
            &worker.public,
            500_000.try_into().unwrap(),
        )
        .unwrap();
    assert_eq!(result.len(), 1);
    let grant = URL_SAFE_NO_PAD.encode(canonical(&result[0]["grant"]).unwrap());
    let digest = layout.parts[0].sha256;
    let request = |hash: Sha256Digest, nonce: &str, with_grant: &str| {
        let target = format!("/v2/fusion/storage/{hash}/parts/{digest}");
        let at = clock.load(Ordering::Acquire);
        let preimage = Kc2Request {
            method: "GET",
            target: &target,
            device: &id,
            timestamp: at.try_into().unwrap(),
            nonce,
            body: b"",
        }
        .signing_bytes()
        .unwrap();
        Request::get(target)
            .header("x-kc-fusion-grant", with_grant)
            .header("x-kc-device", id.as_str())
            .header("x-kc-ts", at)
            .header("x-kc-nonce", nonce)
            .header(
                "x-kc-sig",
                STANDARD.encode(worker.key.sign(&preimage).to_bytes()),
            )
            .body(Bytes::new())
            .unwrap()
    };
    let fresh = "0".repeat(32);
    assert_eq!(
        peer.handle(request(alt, &fresh, &grant)).await.status(),
        StatusCode::FORBIDDEN
    );
    let response = peer.handle(request(layout.sha256, &fresh, &grant)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.into_body().as_ref(), bytes);
    drop(peer);
    let mut opened = None;
    for _ in 0..30 {
        match reactor(profile.clone()).await {
            Ok(peer) => {
                opened = Some(peer);
                break;
            }
            Err(e) if e.code == ErrorCode::Conflict => {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await
            }
            Err(e) => panic!("{e}"),
        }
    }
    let peer = opened.expect("replica writer should reopen");
    assert_eq!(
        peer.handle(request(layout.sha256, &fresh, &grant))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        peer.handle(request(layout.sha256, &"1".repeat(32), &grant))
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    clock.store(560_000, Ordering::Release);
    assert_eq!(
        peer.handle(request(layout.sha256, &"2".repeat(32), &grant))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn storage_grants_select_only_replicas_with_the_exact_signed_geometry() {
    use crate::peer::{PeerReader, Registration, StoragePeer, layout_digest};
    use kvalah_core::{AssignmentId, DeviceId};
    use kvalah_storage::StreamLayout;
    use serde_json::json;
    use std::io::Cursor;

    let temp = kvalah_platform::private_tempdir().unwrap();
    let signer = identity();
    let authority = PublicIdentity::from_spki_b64(&signer.public).unwrap();
    let device: DeviceId = format!("dev-{}", "35".repeat(16)).parse().unwrap();
    let id: AssignmentId = "a9999999-0000-4000-a000-000000000002".parse().unwrap();
    let bytes = vec![19; (4 << 20) + 1];
    let layout =
        |width| StreamLayout::index_with_parts(&mut Cursor::new(&bytes), 8 << 20, width).unwrap();
    let coarse = layout(4 << 20);
    let fine = layout(512 << 10);
    assert_eq!(coarse.sha256, fine.sha256);
    let registration = |id: &str, layout: &StreamLayout| Registration {
        id: id.into(),
        endpoint: "https://127.0.0.1:4000".into(),
        fingerprint: ["AB"; 32].join(":"),
        artifacts: vec![layout.sha256],
        layout_digests: [(layout.sha256, layout_digest(layout).unwrap())].into(),
    };
    let old = registration("old", &coarse);
    let new = registration("new", &fine);
    let mut expert = json!(fine);
    expert["kind"] = json!("expert");
    let manifest = json!({"format":"kvalah-expert-fusion/v1","kind":"worker-task","device":device,
        "id":id,"expires":560_000,"parent":fine.sha256,"artifacts":[expert]});
    let assignment = json!({"manifest":manifest,"signature":signer.sign(&manifest).unwrap()});
    let grant = |peers| {
        signer.storage_sources(
            peers,
            &assignment,
            &device,
            &signer.public,
            500_000.try_into().unwrap(),
        )
    };
    assert!(grant(vec![old.clone()]).unwrap().is_empty());
    let grants = grant(vec![old, new.clone()]).unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0]["id"], new.id);
    assert_eq!(
        grants[0]["grant"]["manifest"]["layout_sha256"],
        json!(layout_digest(&fine).unwrap())
    );
    assert!(
        PeerReader::open(
            new.clone(),
            grants[0]["grant"].clone(),
            authority.clone(),
            id,
            device,
            coarse.clone(),
        )
        .is_err()
    );
    let profile = Profile::create(&temp.path().join("fine"), Backend::Rust).unwrap();
    let peer = StoragePeer::open(
        profile,
        new,
        authority,
        true,
        16 << 20,
        Arc::new(|| 500_000),
    )
    .await
    .unwrap();
    let wrong = signer.sign_replica(&coarse).unwrap();
    assert_eq!(
        peer.replicate(&wrong, Cursor::new(bytes.clone()))
            .await
            .unwrap_err()
            .code,
        ErrorCode::ForbiddenScope
    );
    let expected = signer.sign_replica(&fine).unwrap();
    assert_eq!(
        peer.replicate(&expected, Cursor::new(bytes)).await.unwrap(),
        fine.sha256
    );
}

#[tokio::test]
async fn fusion_registry_keeps_the_accepted_parent_and_cursor_through_rejection_and_fork() {
    use kvalah_core::TrainCursor;
    use kvalah_fusion::{
        evaluation::{Split, ValidationScore, quality_gate},
        registry::{Append, CursorMode, ExpertVersion, Fork, Registry, Status},
        round::QualityRule,
    };
    use kvalah_protocol::tensors::{Layout, Tensor, write_tensors};
    use serde_json::json;
    use std::io::Read;

    let temp = kvalah_platform::private_tempdir().unwrap();
    let profile = Profile::create(&temp.path().join("registry"), Backend::Rust).unwrap();
    let authority = identity();
    let public = PublicIdentity::from_spki_b64(&authority.public).unwrap();
    let storage = Storage::open(profile, "rust06-registry-check", 32).unwrap();
    let registry = Registry::new(storage.clone());
    let id = "f0000000-0000-4000-a000-000000000001";
    let fork = "f0000000-0000-4000-a000-000000000002";
    let imported = "f0000000-0000-4000-a000-000000000003";
    let train = sha256(b"synthetic Train manifest");
    let validation = sha256(b"synthetic Validation manifest");
    let at = Timestamp::try_from(1000).unwrap();
    let starting=registry.register(id.into(),serde_json::from_value(json!({"key":"test_expert","name":"Test expert","domain":"CI","kind":"ffa-lora",
        "base":{"revision":"synthetic","backbone_sha256":sha256(b"synthetic model"),"tokenizer_sha256":sha256(b"synthetic tokenizer"),
            "architecture_sha256":sha256(b"synthetic architecture"),"layers":2,"width":2,"parameters":16},
        "layers":[0],"tensors":[{"name":"layers.0.ffn.A","shape":[2,2],"dtype":"F32"},{"name":"layers.0.ffn.B","shape":[2,2],"dtype":"F32"}],
        "license":"MIT","dataset_sha256":train,"rank":2,"alpha":4,
        "training":{"optimizer":"adamw","lr":0.001,"local_steps":4,"grad_accum":1,"clip":1}})).unwrap(),at).await.unwrap();
    assert_eq!(starting.spec.parameters, 8);
    assert!(!starting.spec.tensors[0].trainable);
    let make_weights = |a: f32, b: f32| {
        let mut bytes = Vec::new();
        let t_a = a.to_le_bytes().repeat(4);
        let t_b = b.to_le_bytes().repeat(4);
        write_tensors(
            &mut bytes,
            &[
                Tensor {
                    name: "layers.0.ffn.A",
                    shape: &[2, 2],
                    data: &t_a,
                },
                Tensor {
                    name: "layers.0.ffn.B",
                    shape: &[2, 2],
                    data: &t_b,
                },
            ],
            Layout::Legacy,
            None,
            8192,
        )
        .unwrap();
        bytes
    };
    let write = |head, parent| Append {
        expected_head: head,
        parent_version: parent,
        at,
        metrics: Value::Null,
    };
    let transition = |from, to| registry.transition(id.into(), from, to, at);
    transition(Status::Created, Status::Provisioning)
        .await
        .unwrap();
    registry
        .append_buffer(id.into(), make_weights(1.0, 0.0), write(0, None))
        .await
        .unwrap();
    let cursor = |at: u64| TrainCursor {
        epoch: 0.try_into().unwrap(),
        index: at.try_into().unwrap(),
    };
    assert_eq!(
        registry.accepted_cursor(id.into(), None).await.unwrap(),
        Some(cursor(0))
    );
    transition(Status::Provisioning, Status::Ready)
        .await
        .unwrap();
    transition(Status::Ready, Status::Training).await.unwrap();
    let wrong = registry
        .append_buffer(id.into(), make_weights(2.0, 0.25), write(1, Some(1)))
        .await
        .unwrap_err();
    assert_eq!(wrong.code, ErrorCode::FrozenAChanged);
    let accepted = registry
        .append_buffer(id.into(), make_weights(1.0, 0.25), write(1, Some(1)))
        .await
        .unwrap();
    transition(Status::Training, Status::Evaluating)
        .await
        .unwrap();
    let rule:QualityRule=serde_json::from_value(json!({"require_all_slots":true,"exact_tokens":true,"frozen_tensors":"unchanged",
        "metric":"validation_nll","min_relative_improvement":0.01,"max_relative_perplexity_growth":0.02})).unwrap();
    let score = |sum| ValidationScore {
        split: Split::Validation,
        tokens: 4,
        nll_sum: sum,
    };
    let assess = |candidate| {
        quality_gate(
            &rule,
            validation,
            train,
            4,
            &score(8.0),
            &score(candidate),
            &[],
        )
        .unwrap()
    };
    let hash = |e: &ExpertVersion| e.checkpoint.as_ref().unwrap().hash;
    let at_v2_hash = hash(&accepted);
    assert_eq!(
        registry
            .assess(id.into(), 2, at_v2_hash, assess(7.25), cursor(4), at)
            .await
            .unwrap()
            .status,
        Status::Validated
    );
    registry
        .assess(id.into(), 2, at_v2_hash, assess(7.25), cursor(4), at)
        .await
        .unwrap();
    let replay = registry
        .assess(id.into(), 2, at_v2_hash, assess(7.25), cursor(5), at)
        .await
        .unwrap_err();
    assert_eq!(replay.code, ErrorCode::DuplicateDifferent);
    transition(Status::Validated, Status::Training)
        .await
        .unwrap();
    let rejected = registry
        .append_buffer(id.into(), make_weights(1.0, 0.5), write(2, Some(2)))
        .await
        .unwrap();
    transition(Status::Training, Status::Evaluating)
        .await
        .unwrap();
    assert_eq!(
        registry
            .assess(id.into(), 3, hash(&rejected), assess(9.0), cursor(8), at)
            .await
            .unwrap()
            .status,
        Status::Rejected
    );
    let accepted = registry.training_base(id.into()).await.unwrap();
    assert_eq!(accepted.version, 2);
    assert_eq!(
        registry.accepted_cursor(id.into(), Some(2)).await.unwrap(),
        Some(cursor(4))
    );
    assert_eq!(
        registry.accepted_cursor(id.into(), Some(3)).await.unwrap(),
        None
    );
    let branch = registry
        .fork(
            Fork {
                id: fork.into(),
                source_id: id.into(),
                source_version: 2,
                key: "continue_expert".into(),
                name: "Continued expert".into(),
                training: None,
                mode: CursorMode::Continue,
            },
            at,
        )
        .await
        .unwrap();
    assert_eq!(hash(&branch), at_v2_hash);
    assert_eq!(
        registry.accepted_cursor(fork.into(), None).await.unwrap(),
        Some(cursor(4))
    );
    assert_eq!(registry.get(id.into(), None).await.unwrap().version, 3);
    let (envelope, mut file) = registry
        .export(fork.into(), 1, |value| authority.sign(value))
        .await
        .unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    let document = canonical(&envelope).unwrap();
    let mut corrupted = bytes.clone();
    let last = corrupted.last_mut().unwrap();
    *last ^= 1;
    assert_eq!(
        registry
            .import_buffer(imported.into(), &document, corrupted, &public, at)
            .await
            .unwrap_err()
            .code,
        ErrorCode::HashMismatch
    );
    let imported = registry
        .import_buffer(imported.into(), &document, bytes, &public, at)
        .await
        .unwrap();
    assert_eq!(hash(&imported), at_v2_hash);
    assert_eq!(imported.status, Status::Ready);

    use kvalah_fusion::composition::{
        CompositionRegistry, ExpertRef, ExpertScore, Loop, Recipe, Router, Routing, Scores,
        jobs::{JobSpec, Queue, Stage},
    };
    let composition = CompositionRegistry::new(storage.clone());
    let recipe = Recipe {
        base: accepted.spec.base.clone(),
        experts: vec![ExpertRef {
            id: id.into(),
            version: 2,
        }],
        router: Router {
            mode: Routing::Uniform,
            top_k: 1,
            sha256: None,
        },
        loop_config: Loop {
            start: 0,
            end: 0,
            passes: 1,
            sha256: None,
        },
    };
    let queue = Queue::restore(storage.clone()).await.unwrap();
    let spec = || JobSpec {
        recipe: recipe.clone(),
        fit_loop: false,
        steps: 4,
        lr: 0.001,
    };
    let run = queue
        .enqueue("synthetic-composition".into(), spec(), at)
        .await
        .unwrap();
    assert_eq!(
        queue
            .enqueue("repeat-enqueue".into(), spec(), at)
            .await
            .unwrap()
            .id,
        run.id
    );
    assert!(
        queue
            .next(recipe.base.backbone_sha256)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(run.stages[0].stage, Stage::Validation);
    let stale = queue.begin(run.id.clone(), 0).await.unwrap();
    let restarted = Queue::restore(storage.clone()).await.unwrap();
    let lease = restarted.begin(run.id.clone(), 0).await.unwrap();
    assert_eq!(
        restarted
            .fail(stale, "late process".into(), false)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Stale
    );
    let candidate = composition
        .assemble(recipe.clone(), at, |m| identity().sign(m))
        .await
        .unwrap();
    assert_eq!(candidate.envelope["manifest"]["stats"]["parameters"], 26);
    assert_eq!(candidate.envelope["manifest"]["stats"]["trainable"], 6);
    let scores = |split| Scores {
        split,
        dataset_sha256: validation,
        control_nll: 2.0,
        candidate_nll: 1.9,
        experts: vec![ExpertScore {
            key: "test_expert".into(),
            control_nll: 2.0,
            candidate_nll: 1.9,
        }],
    };
    assert_eq!(
        composition
            .assess(candidate.hash, scores(Split::Test))
            .await
            .unwrap_err()
            .code,
        ErrorCode::ForbiddenScope
    );
    composition
        .assess(candidate.hash, scores(Split::Validation))
        .await
        .unwrap();
    let done = restarted
        .finish(lease, json!({"candidate":candidate.hash}))
        .await
        .unwrap();
    assert_eq!(done.state, "DONE");
    composition
        .publish(candidate.hash, public.clone(), at)
        .await
        .unwrap();
    assert_eq!(
        composition
            .published(public.clone(), recipe.base.backbone_sha256)
            .await
            .unwrap()
            .hash,
        candidate.hash
    );
    let child = composition
        .assemble(recipe.clone(), at, |m| identity().sign(m))
        .await
        .unwrap();
    assert_eq!(child.parent, Some(candidate.hash));
    composition
        .assess(child.hash, scores(Split::Validation))
        .await
        .unwrap();
    composition
        .publish(child.hash, public.clone(), at)
        .await
        .unwrap();
    assert_eq!(
        composition
            .rollback(candidate.hash, public.clone())
            .await
            .unwrap()
            .hash,
        candidate.hash
    );
    assert_eq!(
        composition
            .published(public.clone(), recipe.base.backbone_sha256)
            .await
            .unwrap()
            .hash,
        candidate.hash
    );

    registry
        .transition(fork.into(), Status::Ready, Status::Training, at)
        .await
        .unwrap();
    let other = registry
        .append_buffer(fork.into(), make_weights(1.0, 0.375), write(1, Some(1)))
        .await
        .unwrap();
    registry
        .transition(fork.into(), Status::Training, Status::Evaluating, at)
        .await
        .unwrap();
    registry
        .assess(fork.into(), 2, hash(&other), assess(7.25), cursor(8), at)
        .await
        .unwrap();
    let mut trained = recipe.clone();
    trained.experts.push(ExpertRef {
        id: fork.into(),
        version: 2,
    });
    trained.router.mode = Routing::Token;
    trained.loop_config = Loop {
        start: 0,
        end: 1,
        passes: 2,
        sha256: None,
    };
    let queue = Queue::restore(storage.clone()).await.unwrap();
    let job = queue
        .enqueue(
            "fit-router-loop".into(),
            JobSpec {
                recipe: trained.clone(),
                fit_loop: true,
                steps: 4,
                lr: 0.001,
            },
            at,
        )
        .await
        .unwrap();
    assert_eq!(
        job.stages.iter().map(|s| s.stage).collect::<Vec<_>>(),
        [Stage::Router, Stage::Loop, Stage::Validation]
    );
    assert!(queue.begin(job.id.clone(), 1).await.is_err());
    let save = |tensors: &[Tensor<'_>]| {
        let mut bytes = Vec::new();
        write_tensors(&mut bytes, tensors, Layout::Legacy, None, 8192).unwrap();
        let artifact = kvalah_storage::Artifact {
            sha256: sha256(&bytes),
            bytes: bytes.len() as u64,
        };
        let saved = storage
            .publish_fusion(artifact, std::io::Cursor::new(bytes))
            .unwrap();
        async move {
            saved.resolve().await.unwrap();
            artifact.sha256
        }
    };
    let router_values = 0.25_f32.to_le_bytes().repeat(2);
    let router = save(&[
        Tensor {
            name: "router.layers.0.test_expert",
            shape: &[2],
            data: &router_values,
        },
        Tensor {
            name: "router.layers.0.continue_expert",
            shape: &[2],
            data: &router_values,
        },
    ])
    .await;
    let gates = save(&[Tensor {
        name: "loop.gates",
        shape: &[1],
        data: &0.5_f32.to_le_bytes(),
    }])
    .await;
    let first = queue.begin(job.id.clone(), 0).await.unwrap();
    queue.finish(first, json!({"sha256":router})).await.unwrap();
    let stale = queue.begin(job.id.clone(), 1).await.unwrap();
    let recovered = Queue::restore(storage.clone()).await.unwrap();
    assert_eq!(
        recovered
            .finish(stale, json!({"sha256":gates}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Stale
    );
    let second = recovered.begin(job.id.clone(), 1).await.unwrap();
    recovered
        .finish(second, json!({"sha256":gates}))
        .await
        .unwrap();
    trained.router.sha256 = Some(router);
    trained.loop_config.sha256 = Some(gates);
    let scores = || Scores {
        split: Split::Validation,
        dataset_sha256: validation,
        control_nll: 2.0,
        candidate_nll: 1.9,
        experts: ["test_expert", "continue_expert"]
            .into_iter()
            .map(|key| ExpertScore {
                key: key.into(),
                control_nll: 2.0,
                candidate_nll: 1.9,
            })
            .collect(),
    };
    let mut alternate = trained.clone();
    alternate.loop_config.passes = 1;
    alternate.loop_config.sha256 = None;
    let wrong = composition
        .assemble(alternate, at, |m| identity().sign(m))
        .await
        .unwrap();
    composition.assess(wrong.hash, scores()).await.unwrap();
    let validation_attempt = recovered.begin(job.id.clone(), 2).await.unwrap();
    assert_eq!(
        recovered
            .finish(validation_attempt, json!({"candidate":wrong.hash}))
            .await
            .unwrap_err()
            .code,
        ErrorCode::Stale
    );
    let final_queue = Queue::restore(storage).await.unwrap();
    let qualified = composition
        .assemble(trained.clone(), at, |m| identity().sign(m))
        .await
        .unwrap();
    composition.assess(qualified.hash, scores()).await.unwrap();
    let valid = final_queue.begin(job.id.clone(), 2).await.unwrap();
    assert_eq!(
        final_queue
            .finish(valid, json!({"candidate":qualified.hash}))
            .await
            .unwrap()
            .state,
        "DONE"
    );
    composition
        .publish(qualified.hash, public.clone(), at)
        .await
        .unwrap();
    let reloaded = composition
        .published(public.clone(), trained.base.backbone_sha256)
        .await
        .unwrap();
    assert_eq!(
        reloaded.envelope["manifest"]["router"]["sha256"],
        json!(router)
    );
    assert_eq!(
        reloaded.envelope["manifest"]["loop"]["sha256"],
        json!(gates)
    );
    let inputs = composition
        .open_published(public.clone(), trained.base.backbone_sha256)
        .await
        .unwrap();
    assert_eq!(inputs.composition.hash, qualified.hash);
    assert_eq!(inputs.experts.len(), 2);
    assert_eq!(inputs.router.sha256, Some(router));
    assert_eq!(inputs.loop_config.sha256, Some(gates));
    for weight in inputs
        .experts
        .into_iter()
        .map(|(_, weight)| weight)
        .chain(inputs.router_weights)
        .chain(inputs.loop_weights)
    {
        let digest = kvalah_protocol::hash::sha256_reader(weight.file).unwrap();
        assert_eq!(digest, weight.sha256);
    }
    assert_eq!(
        composition
            .open_published(public, sha256(b"another model"))
            .await
            .unwrap_err()
            .code,
        ErrorCode::ModelUnverified
    );
}
