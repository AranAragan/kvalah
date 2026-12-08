use super::*;
use bytes::Bytes;
use ed25519_dalek::pkcs8::EncodePrivateKey;
use http::Request;
use kvalah_security::{Kc2Request, verify_envelope};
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
        self.send_bytes(app, method, target, body, at).await
    }

    async fn send_bytes(
        &self,
        app: &Coordinator,
        method: &str,
        target: &str,
        body: Vec<u8>,
        at: u64,
    ) -> (u16, Bytes) {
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

const TRAIN: &str = "/v2/fusion/work";

fn weights(b: f32) -> Vec<u8> {
    use kvalah_protocol::tensors::{Layout, Tensor, write_tensors};
    let tensor_a = 1_f32.to_le_bytes().repeat(4);
    let tensor_b = b.to_le_bytes().repeat(4);
    let mut output = Vec::new();
    write_tensors(
        &mut output,
        &[
            Tensor {
                name: "layers.0.ffn.A",
                shape: &[2, 2],
                data: &tensor_a,
            },
            Tensor {
                name: "layers.0.ffn.B",
                shape: &[2, 2],
                data: &tensor_b,
            },
        ],
        Layout::Legacy,
        None,
        4096,
    )
    .unwrap();
    output
}

fn delta_endpoint(b: f32) -> Vec<u8> {
    use kvalah_protocol::tensors::{Layout, Tensor, write_tensors};
    let mut out = Vec::new();
    write_tensors(
        &mut out,
        &[Tensor {
            name: "layers.0.ffn.B",
            shape: &[2, 2],
            data: &b.to_le_bytes().repeat(4),
        }],
        Layout::Legacy,
        None,
        4096,
    )
    .unwrap();
    out
}

async fn claim_training(app: &Coordinator, w: &Worker) -> Value {
    let input = json!({"consent":true,"backend":"cuda","model_sha256":w.model,"available_bytes":1<<30,
        "worker_instance":"99999999-1234-4567-8901-222222222222"});
    let reply = w.call(app, "POST", &format!("{TRAIN}/claim"), input).await;
    assert!(reply["task"].is_object(), "{reply}");
    let envelope = &reply["task"];
    assert_eq!(reply["public_key"], app.identity.public);
    let public = PublicIdentity::from_spki_b64(&app.identity.public).unwrap();
    let _signature = verify_envelope(&canonical(envelope).unwrap(), &public).unwrap();
    envelope["manifest"].clone()
}

async fn submit_update(
    app: &Coordinator,
    w: &Worker,
    f: &Value,
    weights: Vec<u8>,
    step: u64,
) -> Value {
    let endpoint = format!("{TRAIN}/{}", f["id"].as_str().unwrap());
    let tokens = f["expected_tokens"].as_u64().unwrap();
    let mut buf = Cursor::new(&weights);
    let layout = StreamLayout::index(&mut buf, 4096).unwrap();
    let initial = w
        .call(
            app,
            "POST",
            &format!("{endpoint}/upload/begin"),
            json!({"artifact":layout,"tokens":tokens}),
        )
        .await;
    assert_eq!(initial["missing"], json!([0]));
    let route = format!(
        "{endpoint}/upload/parts/0?sha256={}",
        layout.parts[0].sha256
    );
    let mut damaged = weights.clone();
    damaged[0] ^= 1;
    assert_eq!(
        w.send_bytes(app, "PUT", &route, damaged, app.now()).await.0,
        409
    );
    let (status, staged) = w.send_bytes(app, "PUT", &route, weights, app.now()).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&staged));
    assert_eq!(
        serde_json::from_slice::<Value>(&staged).unwrap()["missing"],
        json!([])
    );
    let count_staged = || {
        let id = f["id"].as_str().unwrap().to_owned();
        app.store.read(Store::Fusion, move |db| db.query_row(
            "SELECT coalesce(sum(length(payload)),0) FROM kvalah_rust_fusion_staged_bytes_v1 WHERE id=?",
            [id], |r| r.get::<_,u64>(0)).map_err(sql_error)).unwrap().resolve()
    };
    assert_eq!(count_staged().await.unwrap(), layout.bytes);
    let step_event = json!({"step":step,"loss":2.0,"supervised_tokens":tokens,"compute_ms":1.0});
    let reply = w
        .call(
            app,
            "POST",
            &format!("{endpoint}/renew"),
            json!({"delivery":true,"step":step,"phase":"UPLOADING",
        "step_events":[step_event]}),
        )
        .await;
    assert_eq!(reply["step_ack"], json!([step]));
    let record = json!({"format":"kvalah-fusion-training-receipt/1","assignment_id":f["id"],"device_id":w.id,
        "parent_sha256":f["parent"],"train_sha256":f["artifacts"][1]["sha256"],"round_contract_sha256":f["round_contract_sha256"],
        "update_sha256":layout.sha256,"supervised_tokens":tokens,"steps":f["training"]["local_steps"],"status":"UPDATE_READY",
        "frozen_unchanged":true,"metrics":{"compute_ms":1.0},"governor_events":[],"runtime":f["runtime_evidence"]});
    let evidence =
        json!({"receipt":w.signed(record.clone()),"telemetry":{"wall_ms":12,"compute_ms":1}});
    let url = format!("{endpoint}/upload/complete");
    let raw = serde_json::to_string_pretty(&evidence["receipt"]).unwrap();
    let wire = format!(
        r#"{{"receipt":{raw},"telemetry":{}}}"#,
        evidence["telemetry"]
    )
    .into_bytes();
    let (one, two) = tokio::join!(
        w.send_bytes(app, "POST", &url, wire.clone(), app.now()),
        w.send_bytes(app, "POST", &url, wire, app.now())
    );
    assert_eq!((one.0, two.0), (200, 200));
    assert_eq!(
        serde_json::from_slice::<Value>(&one.1).unwrap()["receipt_sha256"],
        serde_json::from_slice::<Value>(&two.1).unwrap()["receipt_sha256"]
    );
    let accepted = w.call(app, "POST", &url, evidence.clone()).await;
    assert_eq!(count_staged().await.unwrap(), 0);
    let assignment = f["id"].as_str().unwrap().to_owned();
    let raw = raw.into_bytes();
    let saved: (String,Vec<u8>)=app.store.read(Store::Fusion, move |db|
        db.query_row("SELECT wire_sha256,envelope FROM kvalah_rust_fusion_receipt_bytes_v1 WHERE assignment=?",[assignment],
          |r|Ok((r.get(0)?,r.get(1)?))).map_err(sql_error)).unwrap().resolve().await.unwrap();
    assert_eq!(saved.0, sha256(&raw).to_string());
    assert_eq!(saved.1, raw);
    assert_eq!(w.call(app, "POST", &url, evidence).await, accepted);
    let mut changed = record;
    changed["metrics"]["compute_ms"] = json!(1.25);
    w.fail(
        app,
        "POST",
        &url,
        json!({"receipt":w.signed(changed)}),
        ErrorCode::DuplicateDifferent,
    )
    .await;
    accepted
}

async fn pair_validation(
    app: &Coordinator,
    w: &Worker,
    expert: &str,
    version: u64,
    nll: f64,
) -> String {
    let input=safe::<EvaluationRequest>(&json!({"device_id":w.id,"backend":"cuda","evaluation_mode":"paired",
        "operation":"evaluate","split":"validation","dataset_id":"rust06-evaluation-fixture@1","expert_id":expert,"version":version})).unwrap();
    let run = app.start_evaluation(input).await.unwrap();
    let f = w.claim(app).await["task"]["manifest"].clone();
    assert_eq!(f["evaluation_id"], run["id"]);
    assert_eq!(f["evaluation_mode"], "paired");
    let mut r = receipt(&f);
    let mut bare = r["passes"][0].clone();
    let mut candidate = bare.clone();
    bare["sum_nll"] = json!(2.0);
    candidate["mode"] = json!("candidate");
    candidate["sum_nll"] = json!(nll);
    r["passes"] = json!([candidate, bare]);
    r["wall_ms"] = json!(16);
    let url = format!("{ROOT}/{}/receipt", f["assignment_id"].as_str().unwrap());
    let r = w
        .call(
            app,
            "POST",
            &url,
            json!({"session_id":w.session,"envelope":w.signed(r)}),
        )
        .await;
    assert_eq!(r["status"], "COMPLETE");
    run["id"].as_str().unwrap().into()
}

#[tokio::test]
async fn controlled_training_two_rounds_enforce_quorum_late_delivery_and_quality_gated_cursor() {
    use crate::TrainingRequest;
    use kvalah_fusion::{
        registry::{Append, Registry, Status},
        round::Partition,
    };
    let temp = kvalah_platform::private_tempdir().unwrap();
    let profile =
        Profile::create(&temp.path().join("training"), kvalah_storage::Backend::Rust).unwrap();
    let now = Arc::new(AtomicU64::new(1_000_000));
    let time: Clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::Acquire))
    };
    let app = Coordinator::open(profile.clone(), signer(51), time.clone())
        .await
        .unwrap();
    app.enable_fusion_evaluation().await.unwrap();
    app.enable_fusion_training().await.unwrap();
    let model = sha256(b"synthetic official model digest");
    let dataset = catalog(&app, model).await;
    let one = worker(&app, 52, now.clone(), model).await;
    let two = worker(&app, 53, now.clone(), model).await;
    one.heartbeat(&app).await;
    two.heartbeat(&app).await;
    let e = "88888888-0000-4000-a000-123456789001";
    let mut audit = b"tekken.json\0".to_vec();
    audit.extend_from_slice(sha256(b"synthetic tokenizer").as_bytes());
    let registry = Registry::new(app.store.clone());
    let at = app.active_time().unwrap();
    let spec = safe(
        &json!({"key":"fusion_fixture","name":"Controlled Fusion","domain":"CI","kind":"ffa-lora",
        "base":{"revision":REVISION,"backbone_sha256":model,"tokenizer_sha256":sha256(&audit),
            "architecture_sha256":sha256(b"synthetic arch"),"layers":2,"width":2,"parameters":16},
        "layers":[0],"tensors":[{"name":"layers.0.ffn.A","dtype":"F32","shape":[2,2]},
            {"name":"layers.0.ffn.B","dtype":"F32","shape":[2,2]}],"rank":2,"alpha":4,
        "training":{"optimizer":"adamw","local_steps":1,"lr":0.001,"clip":1,"grad_accum":1},
        "license":"MIT","dataset_sha256":dataset,"runtimes":["cuda-nf4"]}),
    )
    .unwrap();
    registry.register(e.into(), spec, at).await.unwrap();
    registry
        .transition(e.into(), Status::Created, Status::Provisioning, at)
        .await
        .unwrap();
    let original = weights(0.0);
    registry
        .append_buffer(
            e.into(),
            original.clone(),
            Append {
                at,
                expected_head: 0,
                parent_version: None,
                metrics: Value::Null,
            },
        )
        .await
        .unwrap();
    registry
        .transition(e.into(), Status::Provisioning, Status::Ready, at)
        .await
        .unwrap();
    // Exercise the separately enabled manual grant lane on the same synthetic
    // expert. Its accepted result has no authority over a managed round.
    let legacy_id = "99999999-0000-4000-a000-123456789001";
    app.enable_legacy_fusion(app.identity.public.clone())
        .await
        .unwrap();
    let expert = registry.get(e.into(), None).await.unwrap();
    let mut artifact =
        serde_json::to_value(StreamLayout::index(&mut Cursor::new(&original), 4096).unwrap())
            .unwrap();
    artifact["kind"] = json!("expert");
    artifact["source"] = json!(sha256(&original));
    let m = json!({"format":"kvalah-expert-fusion/v1","kind":"assignment","id":legacy_id,"device":one.id,
        "expires":app.now()+90_000,"parent":sha256(&original),"schema":expert.spec.schema_sha256,"expert":e,
        "job":{"tokens":1},"artifacts":[artifact]});
    let grant = json!({"signature":app.identity.sign(&m).unwrap(),"manifest":m});
    app.install_legacy_fusion_grant(one.id.clone(), grant.clone())
        .await
        .unwrap();
    let got = one
        .call(&app, "GET", "/v2/fusion/assignment", Value::Null)
        .await;
    assert_eq!(got["envelope"], grant);
    two.fail(
        &app,
        "GET",
        "/v2/fusion/assignment",
        Value::Null,
        ErrorCode::NotFound,
    )
    .await;
    let (code, checkpoint) = one
        .send(
            &app,
            "GET",
            &format!("/v2/fusion/parts/{legacy_id}/{}", sha256(&original)),
            &Value::Null,
        )
        .await;
    assert_eq!(code, 200);
    assert_eq!(checkpoint.as_ref(), original);
    let active = delta_endpoint(0.125);
    let endpoint = format!(
        "/v2/fusion/results/{legacy_id}?sha256={}&tokens=1",
        sha256(&active)
    );
    let (code, receipt) = one
        .send_bytes(&app, "PUT", &endpoint, active.clone(), app.now())
        .await;
    assert_eq!(code, 200, "{}", String::from_utf8_lossy(&receipt));
    let second_ack = one
        .send_bytes(&app, "PUT", &endpoint, active, app.now())
        .await;
    assert_eq!(second_ack, (code, receipt));
    app.revoke_legacy_fusion_grant(one.id.clone())
        .await
        .unwrap();
    one.fail(
        &app,
        "GET",
        "/v2/fusion/assignment",
        Value::Null,
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(registry.get(e.into(), None).await.unwrap().version, 1);
    let req = TrainingRequest {
        id: "11111111-0000-4000-a000-123456789000".into(),
        expert_id: e.into(),
        dataset_id: "rust06-evaluation-fixture@1".into(),
        workers: vec![two.id.clone(), one.id.clone()],
        rounds: 2,
        epochs: 1,
        token_budget: 4,
        partition: Partition::Full,
        adaptive: false,
        allow_waiting: false,
    };
    let preview = app.fusion_training_preview(req.clone()).await.unwrap();
    assert_eq!(preview["contract"]["train_tokens"], 2);
    assert_eq!(preview["contract"]["slots"][0]["device_id"], json!(two.id));
    assert_eq!(preview["contract"]["slots"][0]["train_indices"], json!([0]));
    let approved = safe(&preview["contract_sha256"]).unwrap();
    let mut reversed = req.clone();
    reversed.workers.reverse();
    assert_eq!(
        app.start_fusion_training(reversed, approved)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Stale
    );
    let start = app
        .start_fusion_training(req.clone(), approved)
        .await
        .unwrap();
    assert_eq!(start["status"], "RUNNING");
    let mut different_budget = req.clone();
    different_budget.token_budget += 1;
    assert_eq!(
        app.start_fusion_training(different_budget, approved)
            .await
            .unwrap_err()
            .code,
        ErrorCode::Conflict,
    );
    let first = claim_training(&app, &one).await;
    let second = claim_training(&app, &two).await;
    for stage in ["begin", "complete"] {
        let endpoint = format!("{TRAIN}/{}/upload/{stage}", first["id"].as_str().unwrap());
        two.fail(&app, "POST", &endpoint, json!({}), ErrorCode::NotOwner)
            .await;
        one.fail(&app, "POST", &endpoint, json!({}), ErrorCode::InvalidSchema)
            .await;
    }
    assert_ne!(
        first["artifacts"][1]["sha256"],
        second["artifacts"][1]["sha256"]
    );
    assert_eq!(first["parent"], json!(sha256(&original)));
    assert!(first.get("parameter_mask").is_none());
    let path = format!(
        "{TRAIN}/{}/parts/{}",
        first["id"].as_str().unwrap(),
        first["artifacts"][1]["parts"][0]["sha256"]
            .as_str()
            .unwrap()
    );
    two.fail(&app, "GET", &path, Value::Null, ErrorCode::NotOwner)
        .await;
    let (ok, part) = one.send(&app, "GET", &path, &Value::Null).await;
    assert_eq!(ok, 200);
    assert_eq!(json!(sha256(&part)), first["artifacts"][1]["sha256"]);
    assert!(
        app.start_evaluation(config(&one, "evaluate", "validation"))
            .await
            .unwrap_err()
            .message
            .contains("DEVICE_BUSY")
    );
    now.fetch_add(120_010, Ordering::AcqRel);
    app.tick_fusion_training().await.unwrap();
    let r1 = submit_update(&app, &one, &first, delta_endpoint(0.75), 1).await;
    assert_eq!(r1["status"], "accepted");
    assert_eq!(registry.get(e.into(), None).await.unwrap().version, 1);
    let r2 = submit_update(&app, &two, &second, delta_endpoint(0.25), 1).await;
    let expected = sha256(&weights(0.5));
    assert_eq!(r2["status"], "committed");
    assert_eq!(r2["checkpoint"], json!(expected));
    assert_eq!(registry.training_base(e.into()).await.unwrap().version, 1);
    one.heartbeat(&app).await;
    two.heartbeat(&app).await;
    let v2 = pair_validation(&app, &one, e, 2, 1.8).await;
    // Simulate stopping after Validation commits but before planning the next round.
    let validated = app
        .record_fusion_validation(req.id.clone(), v2.clone())
        .await
        .unwrap();
    assert_eq!(validated["status"], "VALIDATED");
    drop(registry);
    drop(app);
    let app = Coordinator::open(profile, signer(51), time).await.unwrap();
    app.enable_fusion_evaluation().await.unwrap();
    app.enable_fusion_training().await.unwrap();
    let registry = Registry::new(app.store.clone());
    app.tick_fusion_training().await.unwrap();
    app.tick_fusion_training().await.unwrap();
    let continued = app.training_round_evidence(req.id.clone()).await.unwrap();
    assert_eq!(continued["status"], "RUNNING");
    assert_eq!(continued["config"]["round"], 2);
    assert_eq!(continued["config"]["contract"]["parent"], json!(expected));
    assert_eq!(
        continued["config"]["contract"]["slots"][0]["train_indices"],
        json!([2])
    );
    let old = one
        .call(
            &app,
            "GET",
            &format!("{TRAIN}/{}/status", first["id"].as_str().unwrap()),
            Value::Null,
        )
        .await;
    assert_eq!(old["status"], "committed");
    assert_eq!(old["checkpoint"], json!(expected));
    let replay = app
        .finish_fusion_training(req.id.clone(), v2)
        .await
        .unwrap();
    assert_eq!(replay["status"], "RUNNING");
    let next = claim_training(&app, &two).await;
    let last = claim_training(&app, &one).await;
    assert_eq!(
        submit_update(&app, &two, &next, delta_endpoint(0.8), 1).await["status"],
        "accepted"
    );
    assert_eq!(
        submit_update(&app, &one, &last, delta_endpoint(0.9), 1).await["status"],
        "committed"
    );
    let v3 = pair_validation(&app, &two, e, 3, 2.3).await;
    let rejected = app
        .finish_fusion_training(req.id.clone(), v3)
        .await
        .unwrap();
    assert_eq!(rejected["status"], "REJECTED_QUALITY");
    let base = registry.training_base(e.into()).await.unwrap();
    assert_eq!(base.version, 2);
    assert_eq!(
        registry
            .accepted_cursor(e.into(), Some(2))
            .await
            .unwrap()
            .unwrap()
            .index
            .get(),
        2
    );
    assert_eq!(
        registry.accepted_cursor(e.into(), Some(3)).await.unwrap(),
        None
    );
    assert_eq!(base.checkpoint.unwrap().hash, expected);
    let evidence = app.training_round_evidence(req.id).await.unwrap();
    assert_eq!(evidence["assignments"].as_array().unwrap().len(), 4);
    assert_eq!(evidence["config"]["acceptedRounds"], 1);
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
    let mut groups = json!({});
    let mut tokens = json!({});
    for (i, split) in ["train", "validation", "test"].into_iter().enumerate() {
        let group = sha256(split.as_bytes());
        let n = if split == "train" { 4 } else { 1 };
        let rows=(0..n).map(|j|json!({"id":format!("{split}-{j}"),"group_digest":group,"input_ids":[1,i+10,j+20,3],"target_mask":[0,0,0,1]})).collect::<Vec<_>>();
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
        shards[split] = json!([{"sha256":sha256,"rows":n}]);
        fingerprints[split] = json!(kvalah_protocol::hash::sha256(
            &canonical(&json!([group])).unwrap()
        ));
        counts[split] = json!(n);
        groups[split] = json!(1);
        tokens[split] = json!({"supervised":n,"processed":4*n});
    }
    let dataset = json!({"profile_id":PROFILE,"dataset_id":"rust06-evaluation-fixture","revision":"1","synthetic":true,
        "license":"MIT","max_length":256,"tokenizer_hash":tokenizer,"split_counts":counts,
        "tokens_by_split":tokens,"shards":shards,"group_audit":{"version":1,"counts":groups,"fingerprints":fingerprints}});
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

#[tokio::test]
async fn cuda_calibration_cannot_admit_a_different_uuid_or_use_legacy_measurements() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let profile = Profile::create(
        &temp.path().join("cuda-binding"),
        kvalah_storage::Backend::Rust,
    )
    .unwrap();
    let clock = Arc::new(AtomicU64::new(1_000_000));
    let now = clock.clone();
    let app = Coordinator::open(
        profile,
        signer(32),
        Arc::new(move || now.load(Ordering::Acquire)),
    )
    .await
    .unwrap();
    let model = sha256(b"synthetic official model digest");
    catalog(&app, model).await;
    app.enable_fusion_evaluation().await.unwrap();
    let mut w = worker(&app, 43, clock, model).await;
    let first = contract::cuda_hardware("00000000-0000-0000-0000-00000000000a").unwrap();
    let second = contract::cuda_hardware("00000000-0000-0000-0000-00000000000b").unwrap();

    for hardware in [None, Some(first.clone())] {
        if let Some(binding) = hardware {
            w.caps["evaluation_hardware"] = binding;
        }
        w.heartbeat(&app).await;
        if !w.caps["evaluation_hardware"].is_null() {
            let denied = app
                .start_evaluation(config(&w, "evaluate", "validation"))
                .await
                .unwrap_err();
            assert!(
                denied.message.contains("EVALUATION_PREFLIGHT_REQUIRED"),
                "{denied}"
            );
        }
        app.start_evaluation(config(&w, "preflight", "validation"))
            .await
            .unwrap();
        let a = w.claim(&app).await["task"]["manifest"].clone();
        assert_eq!(
            a["memory_profile"]["hardware"],
            w.caps["evaluation_hardware"]
        );
        let record = calibration(&a, app.now());
        let hash = sha256(&canonical(&record).unwrap());
        let id = a["assignment_id"].as_str().unwrap();
        let ack = w
            .call(
                &app,
                "POST",
                &format!("{ROOT}/{id}/receipt"),
                json!({"session_id":w.session,"envelope":w.signed(record)}),
            )
            .await;
        assert_eq!(ack["status"], "COMPLETE");
        app.trust_evaluation_calibration(hash, true).await.unwrap();
    }
    app.start_evaluation(config(&w, "evaluate", "validation"))
        .await
        .unwrap();
    let a = w.claim(&app).await["task"]["manifest"].clone();
    assert_eq!(a["evaluation_hardware"], first);
    assert!(a["memory_requirements"]["calibration_id"].is_string());
    let id = a["assignment_id"].as_str().unwrap();
    w.caps["evaluation_hardware"] = second;
    w.heartbeat(&app).await;
    w.fail(
        &app,
        "POST",
        &format!("{ROOT}/{id}/renew"),
        json!({"session_id":w.session,"phase":"DOWNLOADING","rows":0}),
        ErrorCode::RuntimeMismatch,
    )
    .await;
    app.control_evaluation(id.into(), w.id.clone(), "cancel".into())
        .await
        .unwrap();
    let denied = app
        .start_evaluation(config(&w, "evaluate", "validation"))
        .await
        .unwrap_err();
    assert!(
        denied.message.contains("EVALUATION_PREFLIGHT_REQUIRED"),
        "{denied}"
    );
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
    let claim = |ids| {
        json!({"session_id":w.session,"protocol_version":1,
        "consent":true,"backend":"cuda","model_sha256":w.model,"available_bytes":1<<30,
        "calibration_ids":ids})
    };
    for ids in [json!([]), json!([sha256(b"wrong preflight")])] {
        let blocked = w
            .call(&app, "POST", &format!("{ROOT}/claim"), claim(ids))
            .await;
        assert!(blocked["task"].is_null());
        assert_eq!(blocked["decision"]["code"], "EVALUATION_PREFLIGHT_REQUIRED");
    }
    let f = w
        .call(&app, "POST", &format!("{ROOT}/claim"), claim(json!([id])))
        .await["task"]["manifest"]
        .clone();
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
