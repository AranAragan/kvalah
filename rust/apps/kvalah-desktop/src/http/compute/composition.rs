use super::{datasets, participation::domain, preparation, *};
use kvalah_core::ErrorCode;
use kvalah_fusion::{
    composition::{
        Composition, ExpertScore, Scores,
        jobs::{Job, JobSpec, Queue, Stage},
    },
    evaluation::Split,
    registry::ExpertVersion,
    round::TrainRow,
};
use kvalah_protocol::hash::sha256;
use kvalah_scheduler::Workload;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::copy,
    path::Path,
    sync::Weak,
};
use tokio::sync::OnceCell;

#[derive(Default)]
pub(super) struct Manager {
    queue: OnceCell<Queue>,
    active: Mutex<Option<(String, CancellationToken)>>,
}

impl Manager {
    async fn queue(&self, coord: &Coordinator) -> ApiResult<&Queue> {
        self.queue
            .get_or_try_init(|| async { coord.desktop_restore_compositions().await })
            .await
            .map_err(bridge_error)
    }

    pub async fn catalog(&self, coord: &Coordinator) -> ApiResult<Vec<Job>> {
        self.queue(coord).await?.list().await.map_err(bridge_error)
    }

    pub async fn control(&self, coord: &Coordinator, input: Value) -> ApiResult<Value> {
        let id = string(&input, "id")?.to_owned();
        let action = string(&input, "action")?.to_owned();
        let result = self
            .queue(coord)
            .await?
            .control(id.clone(), action.clone())
            .await
            .map_err(bridge_error)?;
        if action != "resume"
            && let Some((running, token)) = &*self.active.lock().await
            && *running == id
        {
            token.cancel();
        }
        serde_json::to_value(result).map_err(|_| invalid())
    }

    pub async fn start(
        &self,
        app: &App,
        prefs: &Preferences,
        coord: &Coordinator,
        input: Value,
        stop: CancellationToken,
    ) -> ApiResult<Value> {
        let runtime = Runtime::selected(app, prefs)?;
        if input["hash"].is_string() {
            let candidate = coord
                .desktop_compositions()
                .get(digest(&input, "hash")?)
                .await
                .map_err(bridge_error)?;
            if candidate.status != "CANDIDATE" || candidate.assessment.is_some() {
                return Err(domain(
                    ErrorCode::Conflict,
                    "Select an unevaluated composition candidate",
                ));
            }
            let recipe: Recipe = decode(candidate.envelope["manifest"].clone())?;
            let spec = JobSpec {
                recipe,
                fit_loop: false,
                steps: 8,
                lr: 0.005,
            };
            let finished = validate(runtime, coord, &spec, candidate, stop).await?;
            return serde_json::to_value(finished).map_err(|_| invalid());
        }
        let requested: Compose = decode(input)?;
        let steps = requested.steps.unwrap_or(8);
        let lr = requested.lr.unwrap_or(0.005);
        let valid = (1..=16).contains(&requested.experts.len())
            && (2..=128).contains(&steps)
            && lr.is_finite()
            && 0.0 < lr
            && lr <= 0.1
            && matches!(requested.router_mode, Routing::Token | Routing::Uniform);
        if !valid {
            return Err(invalid());
        }
        if (requested.router_mode == Routing::Token || requested.fit_loop)
            && !prefs.participation.has_consent()
        {
            return Err(domain(
                ErrorCode::ConsentRequired,
                "Accept current laboratory consent before fitting composition parameters",
            ));
        }
        let registry = coord.desktop_experts();
        let mut experts = Vec::new();
        for reference in &requested.experts {
            experts.push(
                registry
                    .get(reference.id.clone(), Some(reference.version))
                    .await
                    .map_err(bridge_error)?,
            );
        }
        let base = experts[0].spec.base.clone();
        if base.backbone_sha256 != runtime.model.files_digest {
            return Err(domain(
                ErrorCode::ModelUnverified,
                "Composition differs from the loaded backbone",
            ));
        }
        if requested.router_mode == Routing::Token
            && !experts.iter().enumerate().any(|(index, first)| {
                experts[index + 1..].iter().any(|next| {
                    first
                        .spec
                        .layers
                        .iter()
                        .any(|layer| next.spec.layers.contains(layer))
                })
            })
        {
            return Err(domain(
                ErrorCode::InvalidSchema,
                "Learned Router requires two experts on a shared layer",
            ));
        }
        let loop_input = requested.loop_config;
        let spec = JobSpec {
            recipe: Recipe {
                base,
                experts: requested.experts,
                router: Router {
                    mode: requested.router_mode,
                    top_k: requested.top_k.unwrap_or(1),
                    sha256: None,
                },
                loop_config: Loop {
                    start: loop_input.start.unwrap_or(0),
                    end: loop_input.end.unwrap_or(0),
                    passes: loop_input.passes.unwrap_or(1),
                    sha256: None,
                },
            },
            fit_loop: requested.fit_loop,
            steps,
            lr,
        };
        let queued = self
            .queue(coord)
            .await?
            .enqueue(
                id()?,
                spec,
                Timestamp::try_from(clock()).map_err(bridge_error)?,
            )
            .await
            .map_err(bridge_error)?;
        serde_json::to_value(queued).map_err(|_| invalid())
    }
}

fn uniform() -> Routing {
    Routing::Uniform
}

#[derive(Deserialize)]
struct Compose {
    experts: Vec<ExpertRef>,
    #[serde(default = "uniform")]
    router_mode: Routing,
    top_k: Option<usize>,
    steps: Option<u64>,
    lr: Option<f64>,
    #[serde(default)]
    fit_loop: bool,
    #[serde(rename = "loop", default)]
    loop_config: LoopInput,
}

struct Runtime {
    context: preparation::LocalContext,
    checked: preparation::Runtime,
    model: preparation::Model,
}

impl Runtime {
    fn selected(app: &App, prefs: &Preferences) -> ApiResult<Self> {
        let checked = prefs
            .setup
            .runtime
            .as_ref()
            .filter(|r| r.backend == "torch-cpu-test")
            .ok_or_else(|| {
                domain(
                    ErrorCode::RuntimeRequired,
                    "Configure an admitted Torch CPU composition runtime",
                )
            })?
            .clone();
        let model = prefs
            .setup
            .model
            .as_ref()
            .filter(|m| m.architecture_ok && m.variant_id == "cpu-test")
            .ok_or_else(|| domain(ErrorCode::ModelRequired, "Select the verified CPU backbone"))?
            .clone();
        if prefs.setup.profile_id != preparation::TEST_PROFILE || !prefs.setup.verified_preflight()
        {
            return Err(domain(
                ErrorCode::PreflightFailed,
                "A fresh preflight for the selected runtime is required",
            ));
        }
        Ok(Self {
            context: preparation::LocalContext::new(&app.compute, app, prefs)?,
            checked,
            model,
        })
    }
}

pub(super) async fn supervise(
    app: Weak<App>,
    coordinator: Arc<Coordinator>,
    manager: Arc<Manager>,
    stop: CancellationToken,
) {
    let mut delay = Duration::from_millis(300);
    loop {
        tokio::select! {_=stop.cancelled()=>break,_=tokio::time::sleep(delay)=>{}}
        let Some(app) = app.upgrade() else {
            break;
        };
        let Ok(prefs) = app.compute.inner.try_lock().map(|s| s.preferences.clone()) else {
            continue;
        };
        if !prefs.fusion || !coordinator.ready() {
            continue;
        }
        let Ok(runtime) = Runtime::selected(&app, &prefs) else {
            continue;
        };
        let Ok(queue) = manager.queue(&coordinator).await else {
            continue;
        };
        let Ok(Some(job)) = queue.next(runtime.model.files_digest).await else {
            continue;
        };
        let Some(progress) = job.stages.iter().find(|item| item.state == "QUEUED") else {
            continue;
        };
        if progress.stage != Stage::Validation && !prefs.participation.has_consent() {
            continue;
        }
        let active = stop.child_token();
        let mut slot = manager.active.lock().await;
        let Ok(attempt) = queue.begin(job.id.clone(), progress.ordinal).await else {
            continue;
        };
        *slot = Some((job.id.clone(), active.clone()));
        drop(slot);
        let result = execute(runtime, &coordinator, &job, progress.stage, active).await;
        *manager.active.lock().await = None;
        delay = match result {
            Ok(result) => {
                let _ = queue.finish(attempt, result).await;
                Duration::from_millis(300)
            }
            Err(error) => {
                let code = error.code.unwrap_or("UNAVAILABLE");
                let retry = matches!(
                    code,
                    "STOPPED" | "PAUSED" | "CONFLICT" | "UNAVAILABLE" | "RESOURCE_BUSY"
                );
                let _ = queue.fail(attempt, code.to_owned(), retry).await;
                if retry {
                    Duration::from_secs(5)
                } else {
                    Duration::from_millis(300)
                }
            }
        };
    }
}

async fn execute(
    runtime: Runtime,
    coord: &Coordinator,
    job: &Job,
    stage: Stage,
    stop: CancellationToken,
) -> ApiResult<Value> {
    let mut recipe = job.spec.recipe.clone();
    for item in &job.stages {
        if let Some(result) = &item.result {
            match item.stage {
                Stage::Router => recipe.router.sha256 = Some(digest(result, "sha256")?),
                Stage::Loop => recipe.loop_config.sha256 = Some(digest(result, "sha256")?),
                Stage::Validation => {}
            }
        }
    }
    let spec = JobSpec {
        recipe,
        fit_loop: job.spec.fit_loop,
        steps: job.spec.steps,
        lr: job.spec.lr,
    };
    if stage == Stage::Validation {
        let candidate = coord
            .desktop_assemble(spec.recipe.clone())
            .await
            .map_err(bridge_error)?;
        let evaluated = if candidate.assessment.is_some() {
            candidate
        } else {
            validate(runtime, coord, &spec, candidate, stop).await?
        };
        return Ok(
            json!({"candidate":evaluated.hash,"passed":evaluated.assessment.is_some_and(|record|record["passed"]==true)}),
        );
    }
    let (data, _, _) = measure(runtime, coord, &spec, stage, stop).await?;
    Ok(data)
}

async fn validate(
    runtime: Runtime,
    coord: &Coordinator,
    spec: &JobSpec,
    candidate: Composition,
    stop: CancellationToken,
) -> ApiResult<Composition> {
    let (data, sha, tokens) =
        measure(runtime, coord, spec, Stage::Validation, stop.clone()).await?;
    if stop.is_cancelled() {
        return Err(domain(
            ErrorCode::Stopped,
            "Composition Validation was cancelled",
        ));
    }
    if data["tokens"] != tokens {
        return Err(domain(
            ErrorCode::TokenMismatch,
            "Composition evaluated a different token budget",
        ));
    }
    let experts: Vec<ExpertScore> = decode(data["experts"].clone())?;
    let scores = Scores {
        split: Split::Validation,
        dataset_sha256: sha,
        control_nll: data["control_nll"].as_f64().ok_or_else(invalid)?,
        candidate_nll: data["candidate_nll"].as_f64().ok_or_else(invalid)?,
        experts,
    };
    coord
        .desktop_compositions()
        .assess(candidate.hash, scores)
        .await
        .map_err(bridge_error)
}

struct Samples {
    bytes: Vec<u8>,
    digest: Sha256Digest,
    rows: usize,
    tokens: u64,
}

async fn measure(
    runtime: Runtime,
    coord: &Coordinator,
    spec: &JobSpec,
    stage: Stage,
    stop: CancellationToken,
) -> ApiResult<(Value, Sha256Digest, u64)> {
    let fit = stage != Stage::Validation;
    let label = if fit { "train" } else { "validation" };
    if spec.recipe.base.backbone_sha256 != runtime.model.files_digest {
        return Err(domain(
            ErrorCode::ModelUnverified,
            "Composition backing model was changed",
        ));
    }
    let mut selected = BTreeMap::new();
    let mut audit = BTreeMap::new();
    let mut context = 256usize;
    let registry = coord.desktop_experts();
    let scratch = kvalah_platform::private_tempdir().map_err(|_| unavailable())?;
    let directory = scratch.path().join("composition");
    fs::create_dir(&directory).map_err(|_| unavailable())?;
    let mut experts = Vec::new();
    let mut counts = Vec::new();
    let mut consumed = 0u64;
    let mut digests = Vec::new();
    for (i, reference) in spec.recipe.experts.iter().enumerate() {
        let expert = registry
            .get(reference.id.clone(), Some(reference.version))
            .await
            .map_err(bridge_error)?;
        let checkpoint = expert
            .checkpoint
            .as_ref()
            .filter(|value| {
                value
                    .assessment
                    .as_ref()
                    .is_some_and(|r| r["passed"] == true)
            })
            .ok_or_else(|| {
                domain(
                    ErrorCode::InvalidTransition,
                    "Composition requires trained and validated experts",
                )
            })?;
        let key = expert.spec.dataset_sha256.to_string();
        if !selected.contains_key(&key) {
            let dataset = coord
                .desktop_dataset_id_for(expert.spec.dataset_sha256)
                .await
                .map_err(bridge_error)?;
            let validation = coord
                .desktop_dataset_split(dataset.clone(), Split::Validation)
                .await
                .map_err(bridge_error)?;
            if validation.tokenizer != expert.spec.base.tokenizer_sha256 {
                return Err(domain(
                    ErrorCode::DatasetInvalid,
                    "Expert Validation uses a different tokenizer",
                ));
            }
            context = context.max(validation.context);
            for (group, split) in &validation.groups {
                if audit
                    .insert(*group, *split)
                    .is_some_and(|old| old != *split)
                {
                    return Err(domain(
                        ErrorCode::DatasetSplitOverlap,
                        "Composition datasets share a group across splits",
                    ));
                }
            }
            let rows: Vec<TrainRow> = if fit {
                let (manifest, _) = coord
                    .desktop_dataset(dataset.clone())
                    .await
                    .map_err(bridge_error)?;
                let count = manifest["split_counts"]["train"]
                    .as_u64()
                    .ok_or_else(invalid)?
                    .min(spec.steps);
                coord
                    .desktop_dataset_window(dataset, 0, count as usize)
                    .await
                    .map_err(bridge_error)?
                    .into_iter()
                    .map(|(_, row)| row)
                    .collect()
            } else {
                let payload: Value =
                    serde_json::from_slice(&validation.bytes).map_err(|_| invalid())?;
                let values: Vec<TrainRow> = decode(payload["rows"].clone())?;
                values.into_iter().take(32).collect()
            };
            let tokens = rows
                .iter()
                .try_fold(0u64, |sum, row| {
                    row.supervised(validation.context).map(|n| sum + n)
                })
                .map_err(bridge_error)?;
            let bytes = datasets::canonical(&json!({"split":label,"rows":rows}))?;
            selected.insert(
                key.clone(),
                Samples {
                    digest: sha256(&bytes),
                    bytes,
                    rows: rows.len(),
                    tokens,
                },
            );
        }
        let sample = &selected[&key];
        fs::write(directory.join(format!("{label}-{i}.json")), &sample.bytes)
            .map_err(|_| unavailable())?;
        let mut source = registry
            .open_checkpoint(&expert)
            .await
            .map_err(bridge_error)?;
        stage_file(&mut source, &directory, format!("expert-{i}.safetensors"))?;
        let mut view = json!({"spec":expert_spec(&expert),"sha256":checkpoint.hash});
        view[format!("{label}_sha256")] = json!(sample.digest);
        experts.push(view);
        counts.push(sample.rows);
        consumed += sample.tokens;
        digests.push(sample.digest);
    }
    for (name, digest) in [
        ("router", spec.recipe.router.sha256),
        ("loop", spec.recipe.loop_config.sha256),
    ] {
        if let Some(digest) = digest {
            let mut source = coord
                .desktop_composition_parameter(digest)
                .await
                .map_err(bridge_error)?;
            stage_file(&mut source, &directory, format!("{name}.safetensors"))?;
        }
    }
    let mut config = runtime.context.config(runtime.checked.python.clone())?;
    config.fusion_model_dir = Some(runtime.model.model_dir);
    config.test_worker_dir = Some(scratch.path().to_owned());
    let hash = runtime.model.files_digest;
    let mut args = json!({"max_length":context,"experts":experts,"model_files_digest":hash,"router":spec.recipe.router,
        "loop":spec.recipe.loop_config,"steps":spec.steps,"lr":spec.lr});
    if fit {
        args["stage"] = json!(stage);
    }
    let workload = if fit {
        Workload::Training
    } else {
        Workload::Evaluation
    };
    let (result, artifact) = preparation::run_local(
        runtime.context,
        config,
        workload,
        true,
        stop.clone(),
        move |worker, governor, started, stop| {
            if worker.verify_fusion_model().map_err(|_| unavailable())?["files_digest"]
                != json!(hash)
            {
                return Err(domain(
                    ErrorCode::ModelUnverified,
                    "Composition model files changed",
                ));
            }
            let (request, expected) = worker
                .begin_fusion_composition(&directory, args, &counts)
                .map_err(|_| invalid())?;
            let mut used = 0;
            let result = preparation::wait(worker, request, stop, |step| {
                used += 1;
                preparation::verify_policy(
                    governor,
                    preparation::moment(started),
                    if step == 0 {
                        kvalah_governor::Phase::Preflight
                    } else {
                        kvalah_governor::Phase::Compute
                    },
                )
            })?;
            if used != expected {
                return Err(domain(
                    ErrorCode::TokenMismatch,
                    "Composition reported an incomplete permit sequence",
                ));
            }
            let output = if fit {
                Some(datasets::read_file(
                    &directory.join("fitted.safetensors"),
                    64 << 20,
                )?)
            } else {
                None
            };
            drop(scratch);
            Ok((result, output))
        },
    )
    .await?;
    if stop.is_cancelled() {
        return Err(domain(
            ErrorCode::Stopped,
            "Composition stage was cancelled",
        ));
    }
    if let Some(artifact) = artifact {
        coord
            .desktop_put_composition_parameter(artifact, digest(&result, "sha256")?)
            .await
            .map_err(bridge_error)?;
    }
    Ok((result, datasets::digest_json(&json!(digests))?, consumed))
}

fn stage_file(source: &mut File, dir: &Path, name: String) -> ApiResult<()> {
    if source.metadata().map_err(|_| unavailable())?.len() > 64 << 20 {
        return Err(domain(
            ErrorCode::TooLarge,
            "Composition checkpoint exceeds the local runtime limit",
        ));
    }
    let mut file = File::create_new(dir.join(name)).map_err(|_| unavailable())?;
    copy(source, &mut file).map_err(|_| unavailable())?;
    Ok(())
}

fn expert_spec(expert: &ExpertVersion) -> Value {
    let spec = &expert.spec;
    let inner = spec
        .tensors
        .iter()
        .find(|t| t.name.ends_with(".gate.weight"));
    json!({"key":spec.key,"kind":spec.kind,"layers":spec.layers,"rank":spec.rank,"alpha":spec.alpha,
        "intermediate":inner.and_then(|t|t.shape.first()),"training_mode":if inner.is_some_and(|t|!t.trainable){"down"}else{"full"}})
}
