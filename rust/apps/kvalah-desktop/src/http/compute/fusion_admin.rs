use super::{participation::domain, preparation, *};
use kvalah_core::ErrorCode;
use kvalah_fusion::evaluation::Split;
use kvalah_protocol::hash::sha256;
use kvalah_scheduler::Workload;
use std::{fs, io::Read};

pub(super) fn evaluation_request(body: &Value) -> ApiResult<EvaluationRequest> {
    decode(body.get("request").unwrap_or(body).clone())
}

pub(super) fn training_request(
    body: &Value,
    prefs: &Preferences,
    start: bool,
) -> ApiResult<TrainingRequest> {
    if let Some(request) = body.get("request") {
        return decode(request.clone());
    }
    if start && body["share_train"] != true {
        return Err(domain(
            ErrorCode::ConsentRequired,
            "Confirm delivery of the approved Train shards",
        ));
    }
    let model = prefs
        .setup
        .model
        .as_ref()
        .filter(|model| model.architecture_ok)
        .ok_or_else(|| {
            domain(
                ErrorCode::ModelRequired,
                "Select the verified Fusion backbone",
            )
        })?;
    if body["model_sha256"] != json!(model.files_digest)
        || (prefs.setup.profile_id != preparation::TEST_PROFILE && model.provenance != "verified")
    {
        return Err(domain(
            ErrorCode::ModelUnverified,
            "Selected and confirmed Fusion backbone differ",
        ));
    }
    let workers = body["devices"]
        .as_array()
        .filter(|ids| !ids.is_empty() && ids.len() <= 3)
        .ok_or_else(invalid)?;
    if body["quorum"] != workers.len()
        || body
            .get("sampling")
            .is_some_and(|value| value != "sequential")
    {
        return Err(invalid());
    }
    decode(
        json!({"id":body["preview_id"].as_str().map(str::to_owned).map(Ok).unwrap_or_else(id)?,
        "expert_id":body["expert_id"],"dataset_id":body["dataset_id"],"workers":workers,"epochs":body["epochs"],
        "rounds":body["rounds"],"token_budget":body["supervised_token_budget"],"partition":body["partition"].as_str().unwrap_or("full"),
        "adaptive":body["adaptive_steps"]==true,"allow_waiting":body["allow_waiting"]==true}),
    )
}

pub(super) async fn memory_preflight(coord: &Coordinator, body: Value) -> ApiResult<Value> {
    let mut request = body.get("request").unwrap_or(&body).clone();
    if !request["device_id"].is_string() {
        return Err(domain(
            ErrorCode::RuntimeRequired,
            "Select a registered Worker and an exact evaluation profile for memory preflight",
        ));
    }
    request["operation"] = json!("preflight");
    let request: EvaluationRequest = decode(request)?;
    coord.start_evaluation(request).await.map_err(bridge_error)
}

pub(super) async fn version_evaluate(
    app: &App,
    prefs: &Preferences,
    coord: &Coordinator,
    body: Value,
) -> ApiResult<Value> {
    let expert_id = string(&body, "id")?.to_owned();
    let version = body["version"]
        .as_u64()
        .filter(|n| (1..=kvalah_core::MAX_SAFE_INTEGER).contains(n))
        .ok_or_else(invalid)?;
    let split: Split = decode(
        body.get("split")
            .cloned()
            .unwrap_or_else(|| json!("validation")),
    )?;
    let split_name = if split == Split::Test {
        "test"
    } else {
        "validation"
    };
    let registry = coord.desktop_experts();
    let expert = registry
        .get(expert_id.clone(), Some(version))
        .await
        .map_err(bridge_error)?;
    let dataset = coord
        .desktop_dataset_id_for(expert.spec.dataset_sha256)
        .await
        .map_err(bridge_error)?;
    let model = prefs.setup.model.as_ref().filter(|m| m.architecture_ok);
    let runtime = prefs.setup.runtime.as_ref();
    if let Some(worker) = body["device_id"].as_str() {
        let backend = body["backend"].as_str().ok_or_else(invalid)?;
        let request = decode(
            json!({"device_id":worker,"backend":backend,"operation":"evaluate","evaluation_mode":"paired",
            "split":split,"dataset_id":dataset,"expert_id":expert_id,"version":version}),
        )?;
        return coord.start_evaluation(request).await.map_err(bridge_error);
    }
    let (runtime, model) = runtime.zip(model).ok_or_else(|| {
        domain(
            ErrorCode::RuntimeRequired,
            "Configure the pinned local evaluator",
        )
    })?;
    if matches!(runtime.backend.as_str(), "cuda" | "mlx") {
        return super::native_holdout::version(app, prefs, coord, &expert, dataset, split).await;
    }
    if model.files_digest != expert.spec.base.backbone_sha256
        || runtime.backend != "torch-cpu-test"
        || prefs.setup.profile_id != preparation::TEST_PROFILE
        || !prefs.setup.verified_preflight()
    {
        return Err(domain(
            ErrorCode::RuntimeRequired,
            "Configure an admitted CPU evaluator or select a native Evaluation Worker",
        ));
    }
    let checkpoint = expert
        .checkpoint
        .as_ref()
        .ok_or_else(|| domain(ErrorCode::Conflict, "Select an initialized expert"))?
        .hash;
    let selection = coord
        .desktop_dataset_split(dataset, split)
        .await
        .map_err(bridge_error)?;
    if selection.tokenizer != expert.spec.base.tokenizer_sha256 {
        return Err(domain(
            ErrorCode::DatasetInvalid,
            "The evaluator tokenizer differs from the expert snapshot",
        ));
    }
    let mut payload = registry
        .open_checkpoint(&expert)
        .await
        .map_err(bridge_error)?;
    let mut checkpoint_bytes = Vec::new();
    (&mut payload)
        .take((16 << 20) + 1)
        .read_to_end(&mut checkpoint_bytes)
        .map_err(|_| unavailable())?;
    if checkpoint_bytes.len() > 16 << 20 || sha256(&checkpoint_bytes) != checkpoint {
        return Err(domain(
            ErrorCode::HashMismatch,
            "The stored CPU checkpoint changed or exceeds its evaluation budget",
        ));
    }
    let row_count = selection.rows as u64;
    let tokens = selection.tokens;
    let rows_sha = sha256(&selection.bytes);
    let mut context = preparation::LocalContext::new(&app.compute, app, prefs)?;
    context.paused |= prefs.participation.paused;
    let dir = kvalah_platform::private_tempdir().map_err(|_| unavailable())?;
    let workspace = dir.path().join("holdout");
    fs::create_dir(&workspace).map_err(|_| unavailable())?;
    fs::write(workspace.join("rows.json"), selection.bytes).map_err(|_| unavailable())?;
    fs::write(workspace.join("base.safetensors"), checkpoint_bytes).map_err(|_| unavailable())?;
    let mut config = context.config(runtime.python.clone())?;
    config.fusion_model_dir = Some(model.model_dir.clone());
    config.test_worker_dir = Some(dir.path().to_path_buf());
    let model_hash = model.files_digest;
    let observed = runtime.verification["fingerprint"].clone();
    let spec = &expert.spec;
    let inner = spec
        .tensors
        .iter()
        .find(|t| t.name.ends_with(".gate.weight"));
    let args = json!({"expert":{"key":spec.key,"kind":spec.kind,"layers":spec.layers,"rank":spec.rank,"alpha":spec.alpha,
            "intermediate":inner.and_then(|t|t.shape.first()),"training_mode":if inner.is_some_and(|t|!t.trainable){"down"}else{"full"}},
        "model_files_digest":model_hash,"checkpoint_sha256":checkpoint,"rows_sha256":rows_sha,"max_length":selection.context});
    let python = runtime.python.clone();
    let app_version = app.version.clone();
    let stats=preparation::run_local(context,config,Workload::Evaluation,true,app.shutdown.child_token(),
        move|sidecar,governor,started,stop|{
            let probe=sidecar.call("probe",json!({"backend":"torch-cpu-test"}),Duration::from_secs(40)).map_err(|_|unavailable())?;
            let runtime=kvalah_python::identity::checked_probe(&probe,python.to_str().unwrap_or(""),"torch-cpu-test",&app_version)
                .filter(|evidence|evidence["fingerprint"]==observed).ok_or_else(||domain(ErrorCode::RuntimeMismatch,"Evaluator runtime changed"))?;
            if sidecar.verify_fusion_model().map_err(|_|unavailable())?["files_digest"]!=json!(model_hash) {
                return Err(domain(ErrorCode::ModelUnverified,"Evaluator backbone changed"));
            }
            let request=sidecar.begin_fusion_holdout(&workspace,args,row_count,split_name).map_err(|_|unavailable())?;
            let result=preparation::wait(sidecar,request,stop,|step|preparation::verify_policy(governor,preparation::moment(started),
                if step==0{kvalah_governor::Phase::Preflight}else{kvalah_governor::Phase::Compute}))?;
            let _scratch=dir;
            let score=|mode:&str|->ApiResult<(f64,u64)>{
                let part=&result[mode];
                if part["tokens"]!=tokens {return Err(domain(ErrorCode::TokenMismatch,"Pinned holdout supervised token count changed"));}
                let nll=part["nll_sum"].as_f64().filter(|n|n.is_finite()&&*n>0.).ok_or_else(invalid)?;
                let correct=part["correct"].as_u64().filter(|n|*n<=tokens).ok_or_else(invalid)?;
                Ok((nll,correct))
            };
            let (loss,correct)=score("candidate")?;
            let (bare,_)=score("control")?;
            Ok(json!({"split":split_name,"checkpoint_sha256":checkpoint,"rows_sha256":rows_sha,"validation_sha256":
                (split_name=="validation").then_some(rows_sha),"model_sha256":model_hash,"runtime":runtime,"backend":"torch-cpu-test",
                "rows":row_count,"tokens":tokens,"nll":loss/tokens as f64,"summed_nll":loss,"control_nll":bare/tokens as f64,
                "accuracy":correct as f64/tokens as f64,"elapsed_ms":started.elapsed().as_millis() as u64,"optimizer_steps":0}))
        }).await?;
    let binding = json!({"format":"kvalah-expert-fusion/v1","kind":"local-evaluation-only","id":id()?,"expert_id":expert_id,"expert_version":version,"split":split,
        "checkpoint_sha256":checkpoint,"dataset_manifest_sha256":expert.spec.dataset_sha256,"rows_sha256":rows_sha,
        "context":selection.context,"model_sha256":model_hash,"schema_sha256":expert.spec.schema_sha256,
        "expected_rows":row_count,"expected_tokens":tokens,"runtime_evidence":stats["runtime"]});
    coord
        .desktop_record_expert_measurement(expert_id, version, split, binding, stats)
        .await
        .map_err(bridge_error)
}
