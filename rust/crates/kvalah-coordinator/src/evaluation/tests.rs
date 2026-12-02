use super::*;
use bytes::Bytes;
use ed25519_dalek::pkcs8::EncodePrivateKey;
use http::Request;
use kvalah_security::Kc2Request;
use kvalah_storage::Artifact;
use std::{io::Cursor, sync::atomic::AtomicU64};

const ROOT: &str = "/v2/fusion/evaluation";
const REVISION: &str = "ef287ce8b4b5f858eaf679e9d6402265beb8624f";
const MODEL_REPO: &str = "mistralai/Ministral-3-3B-Instruct-2512-BF16";
const PROFILE: &str = "ministral3b-ffa-r8-v1";

fn signer(seed: u8) -> LabIdentity {
    let key = SigningKey::from_bytes(&[seed; 32]).to_pkcs8_der().unwrap();
    LabIdentity::from_pkcs8("proj-000000000001".into(), &STANDARD.encode(key.as_bytes())).unwrap()
}

struct Worker {
    signer: LabIdentity,
    id: DeviceId,
    session: String,
    caps: Value,
    model: Sha256Digest,
    clock: Arc<AtomicU64>,
}

impl Worker {
    async fn send(&self, app: &Coordinator, method: &str, target: &str, v: &Value) -> (u16, Bytes) {
        let at = self.clock.load(Ordering::Acquire);
        let body = if method == "GET" {
            Vec::new()
        } else {
            serde_json::to_vec(v).unwrap()
        };
        let nonce = hex_id::<16>("").unwrap();
        let proof = Kc2Request {
            method,
            target,
            body: &body,
            device: &self.id,
            timestamp: at.try_into().unwrap(),
            nonce: &nonce,
        };
        let signed = STANDARD.encode(
            self.signer
                .key
                .sign(&proof.signing_bytes().unwrap())
                .to_bytes(),
        );
        let reply = app
            .handle(
                Request::builder()
                    .method(method)
                    .uri(target)
                    .header("x-kc-device", self.id.as_str())
                    .header("x-kc-sig", signed)
                    .header("x-kc-ts", at.to_string())
                    .header("x-kc-nonce", nonce)
                    .body(Bytes::from(body))
                    .unwrap(),
            )
            .await;
        (reply.status().as_u16(), reply.into_body())
    }

    async fn call(&self, app: &Coordinator, method: &str, target: &str, v: Value) -> Value {
        let (code, raw) = self.send(app, method, target, &v).await;
        assert_eq!(code, 200, "{}", String::from_utf8_lossy(&raw));
        serde_json::from_slice(&raw).unwrap()
    }

    async fn fail(
        &self,
        app: &Coordinator,
        method: &str,
        target: &str,
        v: Value,
        expected: ErrorCode,
    ) {
        let (code, raw) = self.send(app, method, target, &v).await;
        assert_eq!(
            code,
            expected.http_status(),
            "{}",
            String::from_utf8_lossy(&raw)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&raw).unwrap()["error"]["code"],
            expected.name()
        );
    }

    async fn session(&mut self, app: &Coordinator) {
        let s = self
            .call(app, "POST", "/v2/devices/session", json!({}))
            .await;
        self.session = s["session_id"].as_str().unwrap().into();
    }

    async fn heartbeat(&self, app: &Coordinator) {
        self.call(app,"POST","/v2/devices/heartbeat",json!({"session_id":self.session,"status":{"state":"IDLE","eligible":true},
            "capabilities":self.caps,
            "metrics":{"ram_available_bytes":12_u64<<30,"vram_free_bytes":8_u64<<30,"vram_total_bytes":12_u64<<30,
                "ram_sample_age_ms":0,"gpu_sample_age_ms":0,"temperature_c":45,"fusion_ram_reserve_bytes":512<<20,
                "fusion_vram_reserve_bytes":512<<20,"fusion_opt_in":1,"fusion_duty_pct":25,
                "fusion_cache_bytes":10_u64<<30,"traffic_remaining":2_u64<<30}})).await;
    }

    async fn claim(&self, app: &Coordinator) -> Value {
        self.call(
            app,
            "POST",
            &format!("{ROOT}/claim"),
            json!({"session_id":self.session,"protocol_version":1,
            "consent":true,"backend":"cuda","model_sha256":self.model,"available_bytes":1<<30}),
        )
        .await
    }

    fn signed(&self, record: Value) -> Value {
        json!({"signature":self.signer.sign(&record).unwrap(),"record":record})
    }
}

async fn worker(app: &Coordinator, seed: u8, clock: Arc<AtomicU64>, model: Sha256Digest) -> Worker {
    let id: DeviceId = format!("dev-{}", format!("{seed:02x}").repeat(16))
        .parse()
        .unwrap();
    let signer = signer(seed);
    let key = signer.public.clone();
    let uid = id.clone();
    app.write(move|tx|{
        tx.execute("INSERT INTO devices(id,public_key,alias,state,created_at,approved_at) VALUES(?,?,'evaluation fixture','active',1,1)",
            params![uid.as_str(),key]).map_err(sql_error)?;
        Ok(())
    }).await.unwrap();
    let runtime = json!({"os":"win32","os_version":"11","python":"3.12.10","mlx":null,"torch":"2.9.1+cu128",
        "sidecar":"0.4.0","kvalah":"v0.10.0-fusion.1.dev.8"});
    let caps = json!({"backend":"cuda","preflight_ok":true,"preflight_max_length":256,"fusion_evaluation_v1":true,
        "fusion_reliable_v1":true,"runtime":runtime,"runtime_check":{"checked_at":clock.load(Ordering::Acquire),
            "app_version":runtime["kvalah"],"evidence":{"protocol":1,"backend":"cuda","runtime":runtime,
                "fingerprint":sha256(b"synthetic runtime fingerprint")}},
        "variants":[{"profile_id":PROFILE,"variant_id":"cuda-nf4","files_digest":model}]});
    let mut w = Worker {
        signer,
        id,
        session: String::new(),
        caps,
        model,
        clock,
    };
    w.session(app).await;
    w
}

async fn catalog(app: &Coordinator, official: Sha256Digest) -> Sha256Digest {
    let token = sha256(b"synthetic tokenizer");
    let mut audit = b"tekken.json\0".to_vec();
    audit.extend_from_slice(token.as_bytes());
    let tokenizer = sha256(&audit);
    let mut shards = json!({});
    let mut fingerprints = json!({});
    let mut counts = json!({});
    let mut tokens = json!({});
    for (i, split) in ["train", "validation", "test"].into_iter().enumerate() {
        let group = sha256(split.as_bytes());
        let rows =
            json!([{"id":split,"group_digest":group,"input_ids":[1,i+10,3],"target_mask":[0,0,1]}]);
        let raw=canonical(&json!({"dataset_id":"rust06-evaluation-fixture","revision":"1","split":split,"index":0,"rows":rows})).unwrap();
        let sha256 = sha256(&raw);
        app.store
            .publish_coordinator(
                Artifact {
                    sha256,
                    bytes: raw.len() as u64,
                },
                "shard".into(),
                1,
                Cursor::new(raw),
            )
            .unwrap()
            .resolve()
            .await
            .unwrap();
        shards[split] = json!([{"sha256":sha256,"rows":1}]);
        fingerprints[split] = json!(kvalah_protocol::hash::sha256(
            &canonical(&json!([group])).unwrap()
        ));
        counts[split] = json!(1);
        tokens[split] = json!({"supervised":1,"processed":3});
    }
    let dataset = json!({"profile_id":PROFILE,"dataset_id":"rust06-evaluation-fixture","revision":"1","synthetic":true,
        "license":"MIT","max_length":256,"tokenizer_hash":tokenizer,"split_counts":counts,
        "tokens_by_split":tokens,"shards":shards,"group_audit":{"version":1,"counts":counts,"fingerprints":fingerprints}});
    let raw = canonical(&dataset).unwrap();
    let hash = sha256(&raw);
    let official_proof = json!({"pinned":{"source_revision":REVISION,"source_repo":MODEL_REPO},"provenance_check":{
        "verified":true,"repo":MODEL_REPO,"revision":REVISION},"architecture":{"hidden_size":3072,
        "intermediate_size":8192,"vocab_size":32000},"total_bytes":1_000_000_000});
    let output =
        json!([{"path":"test-only.tensor","sha256":sha256(b"synthetic weights"),"size":512}]);
    let converted = sha256(&canonical(&output).unwrap());
    let local = json!({"local_conversion":{"format":"kvalah-mlx-conversion/1","profile_id":PROFILE,"variant_id":"mlx-4bit",
        "files_digest":converted,"schema_hash":provision::schema().unwrap(),"source":{"status":"official_revision_verified",
            "repo":MODEL_REPO,"revision":REVISION,"files":[{"path":"tekken.json","sha256":token}]},
        "conversion":{"status":"local_attestation","publisher_signed":false,"admin_reviewed":true,
            "output_files":output,"quantization":{"mode":"affine","bits":4,"group_size":64}}}});
    app.write(move |tx| {
        tx.execute(
            "INSERT INTO datasets VALUES ('rust06-evaluation-fixture@1',?,?,1)",
            params![record(&dataset)?, hash.to_string()],
        )
        .map_err(sql_error)?;
        for (variant, digest, provenance, proof) in [
            ("cuda-nf4", official, "verified", official_proof),
            ("mlx-4bit", converted, "locally_attested", local),
        ] {
            tx.execute(
                "INSERT INTO model_variants VALUES(?,?,?,?,?,1)",
                params![
                    PROFILE,
                    variant,
                    digest.to_string(),
                    provenance,
                    record(&proof)?
                ],
            )
            .map_err(sql_error)?;
        }
        Ok(())
    })
    .await
    .unwrap();
    hash
}

fn config(worker: &Worker, operation: &str, split: &str) -> EvaluationRequest {
    serde_json::from_value(json!({"device_id":worker.id,"backend":"cuda","evaluation_mode":"bare","operation":operation,
        "split":split,"dataset_id":"rust06-evaluation-fixture@1"})).unwrap()
}

fn calibration(f: &Value, at: u64) -> Value {
    let samples=["cold","warm"].map(|residency|json!({"residency":residency,"memory_pressure":"normal",
        "allocator_peak_bytes":600_000_000,"process_peak_bytes":500_000_000,"process_baseline_bytes":5_000_000,
        "system_available_start_bytes":12_u64<<30,"system_available_min_bytes":11_u64<<30}));
    json!({"version":1,"method":"fusion-evaluation-cold-warm-v1","profile":f["memory_profile"],
        "assignment_id":f["assignment_id"],"evaluation_id":f["evaluation_id"],"split":f["split"],
        "rows_sha256":f["rows_sha256"],"runtime_evidence":f["runtime_evidence"],"samples":samples,
        "recorded_at":at,"expires_at":at+120_000})
}

fn receipt(f: &Value) -> Value {
    let keys = [
        "assignment_id",
        "evaluation_id",
        "device_id",
        "model_sha256",
        "checkpoint_sha256",
        "validation_sha256",
        "dataset_manifest_sha256",
        "backend",
        "source_revision",
        "quantization",
        "evaluation_mode",
        "split",
        "rows_sha256",
        "runtime_evidence",
    ];
    let mut receipt = json!({"status":"COMPLETE","wall_ms":10,"model_load_ms":1,"allocator_peak_bytes":5_000_000,
        "process_peak_bytes":9_000_000,"memory_pressure":"normal","runtime":f["memory_profile"]["runtime"],"governor_events":[],
        "passes":[{"mode":"bare","rows":f["expected_rows"],"supervised_tokens":f["expected_supervised_tokens"],"sum_nll":2,
            "elapsed_ms":6,"compute_ms":5,"correct_tokens":1,"finite_logits":true,"finite_loss":true}]});
    for key in keys {
        if let Some(value) = f.get(key) {
            receipt[key] = value.clone();
        }
    }
    receipt
}

#[tokio::test]
async fn evaluation_only_protocol_verifies_calibration_and_isolates_test_receipts() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let profile = Profile::create(
        &temp.path().join("evaluation"),
        kvalah_storage::Backend::Rust,
    )
    .unwrap();
    let clock = Arc::new(AtomicU64::new(1_000_000));
    let time: Clock = {
        let now = clock.clone();
        Arc::new(move || now.load(Ordering::Acquire))
    };
    let app = Coordinator::open(profile.clone(), signer(31), time.clone())
        .await
        .unwrap();
    let model = sha256(b"synthetic official model digest");
    catalog(&app, model).await;
    let mut w = worker(&app, 41, clock.clone(), model).await;
    let second = worker(&app, 42, clock.clone(), model).await;
    w.fail(
        &app,
        "POST",
        &format!("{ROOT}/claim"),
        json!({}),
        ErrorCode::NotFound,
    )
    .await;
    app.enable_fusion_evaluation().await.unwrap();
    w.heartbeat(&app).await;
    w.session(&app).await;
    let no_heartbeat = app
        .start_evaluation(config(&w, "preflight", "validation"))
        .await
        .unwrap_err();
    assert!(
        no_heartbeat.message.contains("DEVICE_OFFLINE"),
        "{no_heartbeat}"
    );
    w.heartbeat(&app).await;

    // No filesystem data is downloaded in an evaluation memory preflight.
    let queued = app
        .start_evaluation(config(&w, "preflight", "validation"))
        .await
        .unwrap();
    let f = w.claim(&app).await["task"]["manifest"].clone();
    assert_eq!(queued["id"], f["evaluation_id"]);
    assert!(f["artifacts"].as_array().unwrap().is_empty());
    assert_eq!(f["expected_rows"], 1);
    let preflight = format!("{ROOT}/{}", f["assignment_id"].as_str().unwrap());
    let c = calibration(&f, app.now());
    let id = sha256(&canonical(&c).unwrap());
    let c = w.signed(c);
    let ack = w
        .call(
            &app,
            "POST",
            &format!("{preflight}/receipt"),
            json!({"session_id":w.session,"envelope":c}),
        )
        .await;
    assert_eq!(ack["status"], "COMPLETE");
    let quarantined = app
        .start_evaluation(config(&w, "evaluate", "test"))
        .await
        .unwrap();
    assert!(quarantined["admission"]["required"]["calibration_id"].is_null());
    assert_eq!(
        app.trust_evaluation_calibration(id, true).await.unwrap()["trusted_at"],
        app.now()
    );
    let f = w.claim(&app).await["task"]["manifest"].clone();
    assert_eq!(f["split"], "test");
    assert_eq!(f["expected_supervised_tokens"], 1);
    assert_eq!(f["memory_requirements"]["calibration_id"], json!(id));
    let lease = f["assignment_id"].as_str().unwrap();
    let endpoint = format!("{ROOT}/{lease}");
    let digest = f["artifacts"][0]["parts"][0]["sha256"].as_str().unwrap();
    let forbidden = format!("{endpoint}/parts/{digest}?session_id={}", second.session);
    second
        .fail(&app, "GET", &forbidden, Value::Null, ErrorCode::NotOwner)
        .await;
    let valid = format!("{endpoint}/parts/{digest}?session_id={}", w.session);
    let (status, part) = w.send(&app, "GET", &valid, &Value::Null).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&part));
    assert_eq!(sha256(&part).to_string(), digest);
    assert_eq!(
        serde_json::from_slice::<Value>(&part).unwrap()["split"],
        "test"
    );
    let busy = w
        .call(
            &app,
            "POST",
            "/v2/tasks/claim",
            json!({"session_id":w.session}),
        )
        .await;
    assert_eq!(busy["reason"], "evaluation_in_progress");

    // Resume requires a fresh admitted device and a matching boundary acknowledgement.
    let pause = app
        .control_evaluation(lease.into(), w.id.clone(), "pause".into())
        .await
        .unwrap();
    let renew = format!("{endpoint}/renew");
    let pause = w
        .call(
            &app,
            "POST",
            &renew,
            json!({"session_id":w.session,"phase":"PAUSED","rows":1,
        "boundary":{"revision":pause["revision"],"state":"PAUSED"}}),
        )
        .await;
    assert_eq!(pause["control"]["state"], "PAUSED");
    assert!(pause["correlation_id"].is_string());
    let resume = app
        .control_evaluation(lease.into(), w.id.clone(), "resume".into())
        .await
        .unwrap();
    clock.fetch_add(21_000, Ordering::AcqRel);
    let boundary = json!({"session_id":w.session,"phase":"PAUSED","rows":0,
        "boundary":{"revision":resume["revision"],"state":"RUNNING"}});
    let blocked = w.call(&app, "POST", &renew, boundary.clone()).await;
    assert_eq!(blocked["control"]["admission"], "TELEMETRY_STALE");
    w.heartbeat(&app).await;
    let resumed = w.call(&app, "POST", &renew, boundary).await;
    assert_eq!(resumed["control"]["state"], "RUNNING");

    let r = receipt(&f);
    let mut changed = r.clone();
    changed["passes"][0]["supervised_tokens"] = json!(2);
    w.fail(
        &app,
        "POST",
        &format!("{endpoint}/receipt"),
        json!({"session_id":w.session,"envelope":w.signed(changed)}),
        ErrorCode::TokenMismatch,
    )
    .await;
    let body = json!({"session_id":w.session,"envelope":w.signed(r.clone())});
    let completed = w
        .call(&app, "POST", &format!("{endpoint}/receipt"), body.clone())
        .await;
    let run = quarantined["id"].as_str().unwrap().to_owned();
    let evidence = app.evaluation_evidence(run.clone()).await.unwrap();
    assert_eq!(evidence["run"]["result"]["passes"][0]["nll"], 2.0);
    assert_eq!(evidence["attempts"].as_array().unwrap().len(), 1);
    app.store
        .read(Store::Fusion, move |db| {
            let separate = db
                .query_row(
                    "SELECT result IS NULL FROM fusion_evaluation_runs_v1 WHERE id=?",
                    [run],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(sql_error)?;
            assert!(separate);
            for table in ["fusion_accepted_progress_v1", "expert_validation"] {
                let count: u64 = db
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                    .map_err(sql_error)?;
                assert_eq!(count, 0);
            }
            Ok(())
        })
        .unwrap()
        .resolve()
        .await
        .unwrap();

    // Simulate lost ACK and then restart the profile before querying the durable result.
    app.stop();
    drop(app);
    let mut reopened = None;
    for _ in 0..30 {
        match Coordinator::open(profile.clone(), signer(31), time.clone()).await {
            Ok(app) => {
                reopened = Some(app);
                break;
            }
            Err(e) if e.code == ErrorCode::Conflict => {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await
            }
            Err(e) => panic!("{e}"),
        }
    }
    let app = reopened.expect("isolated writer should reopen");
    app.enable_fusion_evaluation().await.unwrap();
    w.session(&app).await;
    let status = w
        .call(
            &app,
            "GET",
            &format!("{endpoint}/status?session_id={}", w.session),
            Value::Null,
        )
        .await;
    assert_eq!(status, completed);
    assert_eq!(
        w.call(
            &app,
            "POST",
            &format!("{endpoint}/receipt"),
            json!({"session_id":w.session,"envelope":body["envelope"]})
        )
        .await,
        completed
    );
    let mut new = r;
    new["wall_ms"] = json!(11);
    w.fail(
        &app,
        "POST",
        &format!("{endpoint}/receipt"),
        json!({"session_id":w.session,"envelope":w.signed(new)}),
        ErrorCode::DuplicateDifferent,
    )
    .await;
    assert!(w.claim(&app).await["task"].is_null());
}
