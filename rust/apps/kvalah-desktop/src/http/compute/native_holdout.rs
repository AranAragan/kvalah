use super::{participation::domain, preparation, *};
use kvalah_core::ErrorCode;
use kvalah_fusion::{
    evaluation::{Split, uncalibrated_requirements},
    registry::ExpertVersion,
};
use kvalah_governor::{Governor, Phase};
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    dto::Backend,
    hash::{sha256, sha256_file},
};
use kvalah_python::{NativeEvaluation, Request, Supervisor, identity};
use kvalah_scheduler::Workload;
use kvalah_worker::EvaluationSample;
use std::{fs, io, time::Instant};

pub(super) async fn version(
    app: &App,
    prefs: &Preferences,
    coord: &Coordinator,
    expert: &ExpertVersion,
    dataset: String,
    split: Split,
) -> ApiResult<Value> {
    let setup = &prefs.setup;
    let (runtime, model) = setup
        .runtime
        .as_ref()
        .zip(setup.model.as_ref())
        .ok_or_else(invalid)?;
    if setup.profile_id != preparation::OFFICIAL_PROFILE || !model.architecture_ok {
        return Err(domain(
            ErrorCode::ModelUnverified,
            "Select a verified native Fusion model",
        ));
    }
    let backend: Backend = decode(json!(runtime.backend))?;
    let selection = coord
        .desktop_dataset_split(dataset.clone(), split)
        .await
        .map_err(bridge_error)?;
    let (manifest, manifest_sha) = coord.desktop_dataset(dataset).await.map_err(bridge_error)?;
    let mut plan = coord
        .desktop_native_evaluation_plan(backend.clone(), expert, &selection, split)
        .await
        .map_err(bridge_error)?;
    if manifest_sha != expert.spec.dataset_sha256
        || plan["model_sha256"] != json!(model.files_digest)
        || plan["model_variant"] != json!(model.variant_id)
    {
        return Err(domain(
            ErrorCode::ModelUnverified,
            "Native evaluator differs from the pinned holdout",
        ));
    }
    let manifest = canonical_json(
        &serde_json::to_vec(&manifest).map_err(|_| invalid())?,
        Limits {
            input_bytes: 16 << 20,
            output_bytes: 16 << 20,
            ..Limits::default()
        },
    )
    .map_err(bridge_error)?;
    if sha256(&manifest) != manifest_sha {
        return Err(domain(
            ErrorCode::HashMismatch,
            "Stored evaluation manifest changed",
        ));
    }
    let checkpoint = expert.checkpoint.as_ref().ok_or_else(invalid)?.hash;
    let mut weights = coord
        .desktop_experts()
        .open_checkpoint(expert)
        .await
        .map_err(bridge_error)?;
    let requirements = uncalibrated_requirements(&plan).map_err(bridge_error)?;
    let uuid = runtime.probe["cuda_device_uuid"]
        .as_str()
        .map(str::to_owned);
    let context = preparation::LocalContext::new(&app.compute, app, prefs)?;
    let scratch = kvalah_platform::private_tempdir().map_err(|_| unavailable())?;
    let work = scratch.path().join("holdout");
    fs::create_dir(&work).map_err(|_| unavailable())?;
    fs::write(work.join("manifest.json"), manifest).map_err(|_| unavailable())?;
    fs::write(work.join("rows.json"), selection.bytes).map_err(|_| unavailable())?;
    let adapter = work.join("base.safetensors");
    let mut copied = fs::File::create_new(&adapter).map_err(|_| unavailable())?;
    let free = kvalah_platform::volume_space(&copied)
        .map_err(|_| unavailable())?
        .available;
    if free < u128::from(weights.metadata().map_err(|_| unavailable())?.len()) {
        return Err(domain(
            ErrorCode::DiskSpace,
            "Insufficient space for the private holdout workspace",
        ));
    }
    io::copy(&mut weights, &mut copied).map_err(|_| unavailable())?;
    drop(copied);
    if sha256_file(&adapter).map_err(|_| unavailable())? != checkpoint {
        return Err(domain(
            ErrorCode::HashMismatch,
            "Staged evaluation checkpoint changed",
        ));
    }
    let mut config = context.config(runtime.python.clone())?;
    config.native_evaluation = Some(NativeEvaluation {
        backend: backend.clone(),
        model: model.model_dir.clone(),
        scratch: scratch.path().to_path_buf(),
    });
    if cfg!(unix) {
        config.test_unix_guard = Some(std::env::current_exe().map_err(|_| unavailable())?);
    }
    let expected_runtime = runtime.verification.clone();
    let interpreter = runtime.python.clone();
    let version = app.version.clone();
    let digest = model.files_digest;
    let tokens = selection.tokens;
    let rows = selection.rows;
    let eval_plan = plan.clone();
    let admission_backend = backend.clone();
    let admission_policy = context.policy.clone();
    let evaluation_uuid = uuid.clone();
    let admission_requirements = uncalibrated_requirements(&plan).map_err(bridge_error)?;
    let context = context.with_sampler("native_evaluation", move || {
        let sample =
            EvaluationSample::read(&admission_backend, evaluation_uuid.as_deref(), clock())
                .map_err(bridge_error)?;
        sample
            .admit_cold(&admission_policy, &admission_requirements)
            .map_err(bridge_error)?;
        Ok(sample.sensors)
    });
    let stats = preparation::run_local(
        context,
        config,
        Workload::Evaluation,
        true,
        app.shutdown.child_token(),
        move |python, governor, started, stop| {
            let _scratch = scratch;
            let backend_name = eval_plan["backend"].as_str().ok_or_else(invalid)?;
            let probe = python
                .call(
                    "probe",
                    json!({"backend":backend_name}),
                    Duration::from_secs(40),
                )
                .map_err(preparation::python_error)?;
            let verified = identity::checked_probe(
                &probe,
                interpreter.to_str().unwrap_or(""),
                backend_name,
                &version,
            )
            .filter(|actual| {
                *actual == expected_runtime && probe["cuda_device_uuid"].as_str() == uuid.as_deref()
            })
            .ok_or_else(|| {
                domain(
                    ErrorCode::RuntimeMismatch,
                    "Native evaluator or CUDA device changed",
                )
            })?;
            let current =
                EvaluationSample::read(&backend, uuid.as_deref(), clock()).map_err(bridge_error)?;
            current
                .admit_cold(governor.policy(), &requirements)
                .map_err(bridge_error)?;
            governor.set_sensors(current.sensors);
            preparation::verify_policy(governor, preparation::moment(started), Phase::Preflight)?;
            let request = python
                .begin_native_evaluation(&work, &eval_plan)
                .map_err(preparation::python_error)?;
            let measured = wait(
                python,
                request,
                governor,
                started,
                stop,
                &backend,
                uuid.as_deref(),
            )?;
            scores(
                measured,
                &eval_plan,
                rows as u64,
                tokens,
                digest,
                verified,
                started,
            )
        },
    )
    .await?;
    plan["format"] = json!("kvalah-expert-fusion/v1");
    plan["kind"] = json!("local-evaluation-only");
    plan["id"] = json!(id()?);
    plan["runtime_evidence"] = stats["runtime"].clone();
    plan["expected_tokens"] = json!(tokens);
    coord
        .desktop_record_expert_measurement(expert.id.clone(), expert.version, split, plan, stats)
        .await
        .map_err(bridge_error)
}

fn wait(
    python: &Supervisor,
    mut request: Request,
    governor: &mut Governor,
    started: Instant,
    stop: &CancellationToken,
    backend: &Backend,
    cuda_uuid: Option<&str>,
) -> ApiResult<Value> {
    let deadline = Instant::now() + Duration::from_secs(1_800);
    let mut sample_at = Instant::now();
    let mut next = Instant::now();
    let mut sent_at = preparation::moment(started).monotonic_ms;
    let mut step = None;
    loop {
        let now = Instant::now();
        if stop.is_cancelled() || now >= deadline {
            request.cancel();
            return Err(domain(
                ErrorCode::Stopped,
                "Native Fusion evaluation cancelled or timed out",
            ));
        }
        if now >= sample_at {
            let live = EvaluationSample::read(backend, cuda_uuid, clock()).map_err(bridge_error)?;
            live.admit(governor.policy(), 0, 0).map_err(bridge_error)?;
            governor.set_sensors(live.sensors);
            preparation::verify_policy(governor, preparation::moment(started), Phase::Preflight)?;
            sample_at = now + Duration::from_millis(750);
        }
        for event in python
            .take_events()
            .into_iter()
            .filter(|e| e["id"] == request.id)
        {
            match event["type"].as_str() {
                Some("permit_request") => step = Some(event["step"].as_u64().ok_or_else(invalid)?),
                Some(kind @ ("evaluation_progress" | "loaded")) => {
                    let at = preparation::moment(started);
                    let elapsed = at.monotonic_ms.saturating_sub(sent_at);
                    let ms = if kind == "evaluation_progress" {
                        let ms = event["compute_ms"]
                            .as_f64()
                            .filter(|n| n.is_finite() && *n >= 0.)
                            .ok_or_else(invalid)?
                            .ceil() as u64;
                        ms.min(elapsed)
                    } else {
                        elapsed
                    };
                    governor.account(at, elapsed, ms, 0, 0, None);
                    let rest = governor.after_step(ms, sent_at, at).map_err(bridge_error)?;
                    if !rest.is_finite() {
                        return Err(domain(
                            ErrorCode::Paused,
                            "Governor paused native evaluation",
                        ));
                    }
                    next = Instant::now() + Duration::from_millis(rest.ceil() as u64);
                }
                _ => {}
            }
        }
        if let Some(result) = request.try_reply() {
            return result.map_err(preparation::python_error);
        }
        if let Some(ready) = step.take_if(|_| Instant::now() >= next) {
            let at = preparation::moment(started);
            preparation::verify_policy(governor, at, Phase::Compute)?;
            request
                .permit_step(ready)
                .map_err(preparation::python_error)?;
            sent_at = at.monotonic_ms;
        }
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn scores(
    measured: Value,
    plan: &Value,
    rows: u64,
    tokens: u64,
    model: Sha256Digest,
    runtime: Value,
    started: Instant,
) -> ApiResult<Value> {
    let passes = measured["passes"]
        .as_array()
        .filter(|p| p.len() == 2)
        .ok_or_else(invalid)?;
    let score = |i: usize, mode: &str| -> ApiResult<(f64, u64)> {
        let pass = &passes[i];
        if pass["mode"] != mode || pass["rows"] != rows || pass["supervised_tokens"] != tokens {
            return Err(domain(
                ErrorCode::TokenMismatch,
                "Native evaluator did not cover the pinned holdout",
            ));
        }
        let sum = pass["sum_nll"]
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0. && pass["finite_loss"] == true)
            .ok_or_else(invalid)?;
        let correct = pass["correct_tokens"]
            .as_u64()
            .filter(|n| *n <= tokens)
            .ok_or_else(invalid)?;
        Ok((sum, correct))
    };
    let (loss, correct) = score(0, "candidate")?;
    let (bare, _) = score(1, "bare")?;
    Ok(
        json!({"split":plan["split"],"checkpoint_sha256":plan["checkpoint_sha256"],"rows_sha256":plan["rows_sha256"],
        "validation_sha256":(plan["split"] == "validation").then_some(&plan["rows_sha256"]),
        "model_sha256":model,"runtime":runtime,"backend":plan["backend"],"rows":rows,"tokens":tokens,
        "nll":loss/tokens as f64,"summed_nll":loss,"control_nll":bare/tokens as f64,
        "accuracy":correct as f64/tokens as f64,"elapsed_ms":started.elapsed().as_millis() as u64,
        "optimizer_steps":0,"sidecar_result":measured}),
    )
}
