use super::*;
use bytes::Bytes;
use ed25519_dalek::pkcs8::EncodePrivateKey;
use http::{Request, StatusCode};
use kvalah_storage::Backend;

fn identity() -> LabIdentity {
    let pair = SigningKey::from_bytes(&[17; 32]);
    let seed = pair.to_pkcs8_der().unwrap();
    LabIdentity::from_pkcs8(
        "proj-000000000001".into(),
        &STANDARD.encode(seed.as_bytes()),
    )
    .unwrap()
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
    let registry = Registry::new(storage);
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
}
