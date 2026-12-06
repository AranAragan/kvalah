use super::{
    participation::domain,
    preparation::{self, LocalContext},
    *,
};
use kvalah_core::ErrorCode;
use kvalah_fusion::{aggregation::ComputeProfile, evaluation::Split};
use kvalah_protocol::tensors::{Layout, verify_file};
use kvalah_scheduler::Workload;
use std::{io::Cursor, path::Path};

pub(super) struct LocalEvaluator {
    context: LocalContext,
    python: PathBuf,
    backend: String,
    model: preparation::Model,
}

impl LocalEvaluator {
    pub fn configured(app: &App, prefs: &Preferences) -> ApiResult<Self> {
        let runtime = prefs.setup.runtime.as_ref().ok_or_else(|| {
            domain(
                ErrorCode::RuntimeRequired,
                "Verify the local evaluation runtime",
            )
        })?;
        let model = prefs
            .setup
            .model
            .as_ref()
            .filter(|m| m.architecture_ok)
            .ok_or_else(|| domain(ErrorCode::ModelRequired, "Select a compatible local model"))?;
        if !matches!(runtime.backend.as_str(), "mock" | "torch-cpu-test")
            || !prefs.setup.verified_preflight()
        {
            return Err(domain(
                ErrorCode::PreflightFailed,
                "An admitted CPU or mock evaluator is required",
            ));
        }
        Ok(Self {
            context: LocalContext::new(&app.compute, app, prefs)?,
            python: runtime.python.clone(),
            backend: runtime.backend.clone(),
            model: model.clone(),
        })
    }

    pub async fn evaluate(
        &self,
        task: Value,
        checkpoint: Vec<u8>,
        selection: kvalah_fusion::dataset::Selection,
        stop: CancellationToken,
    ) -> ApiResult<Value> {
        let config = self.context.config(self.python.clone())?;
        let model = self.model.clone();
        let backend = self.backend.clone();
        preparation::run_local(
            self.context.clone(),
            config,
            Workload::Evaluation,
            true,
            stop,
            move |sidecar, gov, started, stop| {
                let dir = kvalah_platform::private_tempdir().map_err(|_| unavailable())?;
                std::fs::write(dir.path().join("rows.json"), &selection.bytes)
                    .map_err(|_| unavailable())?;
                std::fs::write(dir.path().join("adapter.safetensors"), checkpoint)
                    .map_err(|_| unavailable())?;
                let model_digest = (backend != "mock").then_some(model.files_digest);
                let request = sidecar
                    .begin_local_evaluate(
                        dir.path(),
                        &model.model_dir,
                        &backend,
                        model_digest,
                        task,
                        selection.rows as u64,
                    )
                    .map_err(|_| unavailable())?;
                let mut metrics = preparation::wait(sidecar, request, stop, |_| {
                    preparation::verify_policy(
                        gov,
                        preparation::moment(started),
                        kvalah_governor::Phase::Preflight,
                    )
                })?;
                if metrics["rows"] != selection.rows
                    || metrics["tokens"] != selection.tokens
                    || metrics["nll"].as_f64().is_none_or(|n| !n.is_finite())
                {
                    return Err(domain(
                        ErrorCode::TokenMismatch,
                        "Evaluation metrics differ from the pinned token and row count",
                    ));
                }
                metrics["backend"] = json!(backend);
                metrics["tokenizer_hash"] = json!(selection.tokenizer);
                metrics["model_files_digest"] = json!(model_digest);
                metrics["optimizer_steps"] = json!(0);
                Ok(metrics)
            },
        )
        .await
    }
}

pub(super) async fn evaluate_test(
    app: &App,
    prefs: &Preferences,
    coord: &Coordinator,
    input: Value,
) -> ApiResult<Value> {
    let id = experiment(&input)?;
    let status = coord
        .experiment_status(id.clone())
        .await
        .map_err(bridge_error)?;
    if status["state"] != "COMPLETED" {
        return Err(domain(
            ErrorCode::InvalidTransition,
            "Complete the experiment before opening the Test split",
        ));
    }
    let (snapshot, bytes) = coord
        .desktop_experiment_checkpoint(id.clone(), false)
        .await
        .map_err(bridge_error)?;
    if snapshot["state"] != "COMPLETED" {
        return Err(domain(
            ErrorCode::InvalidTransition,
            "Complete the experiment before opening the Test split",
        ));
    }
    let hash = digest(&snapshot, "hash")?;
    let prior = &snapshot["eval"]["test"];
    if prior["status"] == "DONE" && prior["checkpoint"] == json!(hash) {
        return Ok(prior.clone());
    }
    let dataset = string(&snapshot["config"], "dataset_id")?.to_owned();
    let (manifest, manifest_sha) = coord
        .desktop_dataset(dataset.clone())
        .await
        .map_err(bridge_error)?;
    let selection = coord
        .desktop_dataset_split(dataset, Split::Test)
        .await
        .map_err(bridge_error)?;
    let evaluator = LocalEvaluator::configured(app, prefs)?;
    let pinned = &snapshot["config"]["desktop_smoke_model"];
    let model_matches = if !pinned.is_null() {
        *pinned == json!(evaluator.model.files_digest)
    } else {
        evaluator.backend == "mock" && snapshot["models"].as_array().is_some_and(Vec::is_empty)
            || snapshot["models"].as_array().is_some_and(|models| {
                models.iter().any(|model| {
                    model["files_digest"] == json!(evaluator.model.files_digest)
                        && model["variant_id"] == evaluator.model.variant_id
                })
            })
    };
    if !model_matches {
        return Err(domain(
            ErrorCode::ModelUnverified,
            "The selected evaluator differs from the immutable model snapshot",
        ));
    }
    let profile = string(&manifest, "profile_id")?;
    if profile != prefs.setup.profile_id || snapshot["config"]["profile_id"] != profile {
        return Err(domain(
            ErrorCode::CheckpointIncompatible,
            "The Test dataset does not match the experiment optimizer profile",
        ));
    }
    let schema = if profile == preparation::TEST_PROFILE {
        ComputeProfile::Smoke
    } else {
        ComputeProfile::Ministral3b
    };
    let verified = verify_file(
        &mut Cursor::new(&bytes),
        bytes.len() as u64,
        Layout::Legacy,
        Some(&schema.specs()),
    )
    .map_err(bridge_error)?;
    if verified.sha256 != hash || json!(verified.frozen) != snapshot["frozen_a_hash"] {
        return Err(domain(
            ErrorCode::FrozenAChanged,
            "Checkpoint differs from the pinned Frozen A",
        ));
    }
    let task = preparation::adapter(profile, selection.context as u64);
    let mut result = evaluator
        .evaluate(task, bytes, selection, app.shutdown.child_token())
        .await?;
    result["round"] = snapshot["round"].clone();
    result["runtime_fingerprint"] = prefs
        .setup
        .runtime
        .as_ref()
        .map(|r| r.verification["fingerprint"].clone())
        .unwrap_or_default();
    coord
        .desktop_record_test(id, hash, manifest_sha, result)
        .await
        .map_err(bridge_error)
}

pub(super) fn export_profile(profile: &str) -> ApiResult<Value> {
    let mut result = preparation::adapter(profile, 256);
    result["id"] = json!(profile);
    result["peft"] = match profile {
        preparation::TEST_PROFILE => {
            json!({"base_model_name_or_path":"local/tiny-mistral","module_prefix":"base_model.model.model.","target_regex":r"model\.layers\.\d+\.self_attn\.(q_proj|v_proj)"})
        }
        preparation::OFFICIAL_PROFILE => {
            json!({"base_model_name_or_path":super::model_assets::SOURCE,"module_prefix":"base_model.model.model.language_model.",
            "target_regex":r"model\.language_model\.layers\.\d+\.self_attn\.(q_proj|v_proj)"})
        }
        _ => return Err(invalid()),
    };
    Ok(result)
}

pub(super) fn publish_files(
    root: &Path,
    name: &str,
    outputs: &[(String, Vec<u8>)],
) -> ApiResult<PathBuf> {
    if !root.is_absolute() {
        return Err(invalid());
    }
    let dir = Directory::open(root).map_err(bridge_error)?;
    dir.create_directory(name).map_err(bridge_error)?;
    let dest = dir.child(name, false).map_err(bridge_error)?;
    for (member, bytes) in outputs {
        dest.create(member, bytes).map_err(bridge_error)?;
    }
    Ok(root.join(name))
}

pub(super) async fn export(
    app: &App,
    prefs: &Preferences,
    coord: &Coordinator,
    input: Value,
) -> ApiResult<Value> {
    let id = string(&input, "experiment_id")?
        .parse()
        .map_err(bridge_error)?;
    let root: PathBuf = decode(input["dir"].clone())?;
    if !root.is_absolute() {
        return Err(invalid());
    }
    Directory::open(&root).map_err(bridge_error)?;
    let runtime = prefs
        .setup
        .runtime
        .as_ref()
        .ok_or_else(|| domain(ErrorCode::RuntimeRequired, "Configure the Python exporter"))?;
    let (snapshot, bytes) = coord
        .desktop_experiment_checkpoint(id, false)
        .await
        .map_err(bridge_error)?;
    let profile = export_profile(string(&snapshot["config"], "profile_id")?)?;
    let basename = format!(
        "kvalah-peft-{}-r{}",
        string(&snapshot, "run_id")?,
        snapshot["round"].as_u64().ok_or_else(invalid)?
    );
    let context = LocalContext::new(&app.compute, app, prefs)?;
    let config = context.config(runtime.python.clone())?;
    let meta = json!({"checkpoint_sha256":snapshot["hash"],"experiment_id":snapshot["experiment_id"],"round":snapshot["round"],
        "schema_hash":snapshot["config"]["schema_hash"],"source_revision":snapshot["config"]["source_revision"]});
    let (report, files) = preparation::run_local(
        context,
        config,
        Workload::ModelLoading,
        true,
        app.shutdown.child_token(),
        move |sidecar, _, _, stop| {
            let scratch = kvalah_platform::private_tempdir().map_err(|_| unavailable())?;
            std::fs::write(scratch.path().join("adapter.safetensors"), bytes)
                .map_err(|_| unavailable())?;
            let request = sidecar
                .begin_local_peft_export(scratch.path(), profile, meta)
                .map_err(|_| unavailable())?;
            let report = preparation::wait(sidecar, request, stop, |_| Err(invalid()))?;
            let export = Directory::open(&scratch.path().join("export")).map_err(bridge_error)?;
            let files = [
                "adapter_model.safetensors",
                "adapter_config.json",
                "kvalah_compute.json",
            ]
            .into_iter()
            .map(|name| {
                export
                    .read(name, 64 << 20)
                    .map_err(bridge_error)?
                    .map(|b| (name.to_owned(), b))
                    .ok_or_else(unavailable)
            })
            .collect::<ApiResult<Vec<_>>>()?;
            Ok((report, files))
        },
    )
    .await?;
    let dir = publish_files(&root, &basename, &files)?;
    Ok(
        json!({"out_dir":dir,"tensors":report["tensors"],"bytes":report["bytes"],"checkpoint_sha256":snapshot["hash"],
        "sha256":kvalah_protocol::hash::sha256(&files[0].1)}),
    )
}
