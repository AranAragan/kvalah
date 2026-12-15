//! Native transport for a bounded, locally provisioned CPU publication.
use super::{
    ApiError, ApiResult, App, Body, Lab, Preferences, bridge_error, clock, decode, error, invalid,
    ok, unavailable,
};
use crate::{http::generation, ownership::Lease};
use hyper::{Response, StatusCode};
use kvalah_core::Sha256Digest;
use kvalah_fusion::{
    composition::{PublishedInputs, PublishedWeight, Routing},
    registry::ExpertKind,
};
use kvalah_governor::{Governor, Ledger, Moment, Phase, Sensors};
use kvalah_python::{
    Config, FusionExpert, FusionGeneration, FusionLoop, FusionMessage, FusionRole, FusionRouting,
    Supervisor,
};
use kvalah_scheduler::Workload;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MODEL: &str = "compute-rust-fusion-model";
const ARTIFACT_LIMIT: u64 = 1 << 20;
const DEADLINE: Duration = Duration::from_secs(50);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Fixture {
    python: PathBuf,
    model_files_digest: Sha256Digest,
    /// Simulated inputs are only accepted by the isolated CPU fixture mode.
    sensors: Sensors,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    hash: Option<Sha256Digest>,
    prompt: Option<String>,
    messages: Option<Vec<FusionMessage>>,
    max_length: Option<u64>,
    max_new_tokens: Option<u64>,
    #[serde(default)]
    stream: bool,
    #[serde(default = "cached")]
    use_cache: bool,
}

fn cached() -> bool {
    true
}

struct Work {
    config: Config,
    profile: PathBuf,
    published: PublishedInputs,
    request: Request,
    governor: Governor,
    ledger: Arc<Mutex<Ledger>>,
    cancel: CancellationToken,
    events: mpsc::Sender<Value>,
}

pub(super) enum Run {
    Stream(Response<Body>),
    Waiting(tokio::task::JoinHandle<ApiResult<Value>>, CancellationToken),
}

impl Run {
    pub(super) async fn response(self) -> ApiResult<Response<Body>> {
        match self {
            Self::Stream(response) => Ok(response),
            Self::Waiting(job, cancel) => {
                let _abort = cancel.drop_guard();
                job.await.map_err(|_| unavailable())?.map(ok)
            }
        }
    }
}

fn paused() -> ApiError {
    ApiError::blocked("PAUSED")
}

fn stopped() -> ApiError {
    ApiError::blocked("STOPPED")
}

fn python_error(e: kvalah_python::Error) -> ApiError {
    let code = match e.code() {
        "INVALID_SCHEMA" => return invalid(),
        "FORBIDDEN" => {
            return error(
                StatusCode::FORBIDDEN,
                "FORBIDDEN_SCOPE",
                "The Fusion fixture crossed its runtime scope",
            );
        }
        "HASH_MISMATCH" => "HASH_MISMATCH",
        "INVALID_TENSOR" => "INVALID_TENSOR",
        "MODEL_UNVERIFIED" => "MODEL_UNVERIFIED",
        "FUSION_CONTEXT" => "FUSION_CONTEXT",
        "NONFINITE" => "NONFINITE",
        "CANCELLED" => return stopped(),
        "SIDECAR_TIMEOUT" => {
            return error(
                StatusCode::GATEWAY_TIMEOUT,
                "SIDECAR_TIMEOUT",
                "The Fusion runtime exceeded its deadline",
            );
        }
        _ => return unavailable(),
    };
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        code,
        "The Fusion runtime rejected the verified publication or request",
    )
}

pub(crate) struct Launch {
    pub events: mpsc::Receiver<Value>,
    sender: mpsc::Sender<Value>,
    pub done: tokio::task::JoinHandle<ApiResult<Value>>,
    pub cancel: CancellationToken,
}

struct Source {
    python: PathBuf,
    model: PathBuf,
    sha: Sha256Digest,
    sensors: Sensors,
    context: u64,
}

fn source(app: &App, lab: &Lab, prefs: &Preferences) -> ApiResult<Source> {
    if let Some(fixture) = lab.fusion_generation.as_ref() {
        app.data.child(MODEL, false).map_err(bridge_error)?;
        return Ok(Source {
            python: fixture.python.clone(),
            model: app.profile.join(MODEL),
            sha: fixture.model_files_digest,
            sensors: fixture.sensors.clone(),
            context: 256,
        });
    }
    let missing = || {
        super::participation::domain(
            kvalah_core::ErrorCode::RuntimeRequired,
            "Configure the runtime for the published composition",
        )
    };
    let runtime = prefs
        .setup
        .runtime
        .as_ref()
        .filter(|r| r.backend == "torch-cpu-test")
        .ok_or_else(missing)?;
    let model = prefs
        .setup
        .model
        .as_ref()
        .filter(|m| m.architecture_ok && m.variant_id == "cpu-test")
        .ok_or_else(missing)?;
    if !prefs.setup.verified_preflight() || prefs.participation.paused {
        return Err(paused());
    }
    let context = super::preparation::LocalContext::new(&app.compute, app, prefs)?;
    Ok(Source {
        python: runtime.python.clone(),
        model: model.model_dir.clone(),
        sha: model.files_digest,
        sensors: context.sample()?,
        context: prefs.setup.preflight["max_length"]
            .as_u64()
            .ok_or_else(invalid)?,
    })
}

pub(super) fn model_digest(app: &App, lab: &Lab, prefs: &Preferences) -> ApiResult<Sha256Digest> {
    source(app, lab, prefs).map(|source| source.sha)
}

pub(super) async fn launch(
    app: &App,
    lab: &Lab,
    prefs: &Preferences,
    input: Value,
    chat: bool,
) -> ApiResult<Launch> {
    let source = source(app, lab, prefs)?;
    let mut request: Request = decode(input)?;
    if chat {
        request.max_length = Some(
            request
                .max_length
                .unwrap_or(source.context)
                .min(source.context),
        );
    }
    if request.prompt.is_some() == request.messages.is_some()
        || request
            .max_length
            .is_some_and(|n| !(2..=source.context).contains(&n))
        || request
            .max_new_tokens
            .is_some_and(|n| !(1..=64).contains(&n))
    {
        return Err(invalid());
    }
    if !chat && app.runtime.lock().expect("Desktop state").active.is_some() {
        return Err(paused());
    }
    let policy = prefs.policy.clone();
    // This fixture has no authoritative local calendar or process memory feed.
    // Policies requiring either sensor are enforced by declining the run.
    if policy.quiet_hours.is_some() || policy.max_worker_mem_gib.is_some() {
        return Err(paused());
    }
    let guard = lab
        .generator
        .clone()
        .try_acquire_owned()
        .map_err(|_| paused())?;
    let ledger = lab
        .generation_ledger
        .lock()
        .map_err(|_| unavailable())?
        .clone();
    let mut governor = Governor::new(policy, ledger).map_err(bridge_error)?;
    governor
        .bind_budget(Arc::new(crate::ownership::budget::Account(
            app.profile.clone(),
            "fusion-generation".into(),
        )))
        .map_err(bridge_error)?;
    let mut sensors = source.sensors;
    sensors.ram_observed_at = sensors.ram_available_bytes.map(|_| clock());
    governor.set_sensors(sensors);
    governor.enable_locally(true);
    if !governor
        .decide(moment(Instant::now()), Phase::Preflight, false, None)
        .run
    {
        return Err(paused());
    }
    kvalah_platform::interpreter(&source.python).map_err(|_| unavailable())?;
    let python_root = app
        .public
        .parent()
        .ok_or_else(unavailable)?
        .join("compute/python")
        .canonicalize()
        .map_err(|_| unavailable())?;
    let published = lab
        .coordinator
        .desktop_open_publication(source.sha, 16, ARTIFACT_LIMIT)
        .await
        .map_err(bridge_error)?;
    if request
        .hash
        .is_some_and(|hash| hash != published.composition.hash)
    {
        return Err(error(
            StatusCode::CONFLICT,
            "STALE",
            "The requested composition is no longer active",
        ));
    }
    let mut config = Config::new(source.python, python_root);
    config.test_backend = true;
    config.fusion_model_dir = Some(source.model);
    if cfg!(unix) {
        config.test_unix_guard = Some(std::env::current_exe().map_err(|_| unavailable())?);
    }
    let cancel = lab.stop.child_token();
    let (sender, receiver) = mpsc::channel(16);
    let events = sender.clone();
    let work = Work {
        config,
        profile: app.profile.clone(),
        published,
        request,
        governor,
        ledger: lab.generation_ledger.clone(),
        cancel: cancel.clone(),
        events,
    };
    let job = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        execute(work)
    });
    Ok(Launch {
        events: receiver,
        sender,
        done: job,
        cancel,
    })
}

pub(super) async fn start(
    app: &App,
    lab: &Lab,
    prefs: &Preferences,
    input: Value,
) -> ApiResult<Run> {
    let stream = input["stream"] == true;
    let Launch {
        events: receiver,
        sender,
        done: job,
        cancel,
    } = launch(app, lab, prefs, input, false).await?;
    if stream {
        let stop = cancel.clone();
        tokio::spawn(async move {
            let result = job.await.unwrap_or_else(|_| Err(unavailable()));
            let event = match result {
                Ok(data) => json!({"type":"result","data":data}),
                Err(e) => json!({"type":"error","code":e.code.unwrap_or("UNAVAILABLE"),
                                 "error":e.detail.unwrap_or_else(||"Fusion generation stopped".to_owned())}),
            };
            tokio::select! { _ = sender.send(event) => {}, () = stop.cancelled() => {} }
        });
        let mut response = generation::stream_response(receiver, cancel);
        response.headers_mut().insert(
            hyper::header::CACHE_CONTROL,
            hyper::header::HeaderValue::from_static("no-store"),
        );
        Ok(Run::Stream(response))
    } else {
        Ok(Run::Waiting(job, cancel))
    }
}

fn moment(started: Instant) -> Moment {
    let now = clock();
    let (day, minute) = kvalah_platform::calendar::local(now).unwrap_or((0, u16::MAX));
    Moment {
        wall_ms: now,
        monotonic_ms: started.elapsed().as_millis() as u64,
        day,
        minute,
    }
}

fn write_weight(
    directory: &Path,
    name: &str,
    mut weight: PublishedWeight,
) -> ApiResult<Sha256Digest> {
    let file = directory.join(name);
    let mut out = File::create_new(file).map_err(|_| unavailable())?;
    let count = io::copy(&mut (&mut weight.file).take(ARTIFACT_LIMIT + 1), &mut out)
        .map_err(|_| unavailable())?;
    if count > ARTIFACT_LIMIT {
        return Err(invalid());
    }
    Ok(weight.sha256)
}

fn stage(
    published: PublishedInputs,
    request: Request,
    directory: &Path,
) -> ApiResult<FusionGeneration> {
    let mut experts = Vec::with_capacity(published.experts.len());
    for (i, (spec, weight)) in published.experts.into_iter().enumerate() {
        if spec.kind != ExpertKind::FfaLora {
            return Err(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "CHECKPOINT_INCOMPATIBLE",
                "The CPU fixture requires FFA-LoRA experts",
            ));
        }
        let sha256 = write_weight(directory, &format!("expert-{i}.safetensors"), weight)?;
        experts.push(FusionExpert {
            key: spec.key,
            layers: spec.layers,
            rank: spec.rank.ok_or_else(invalid)?,
            alpha: spec.alpha.ok_or_else(invalid)?,
            sha256,
        });
    }
    let top_k = published.router.top_k as u64;
    let router = match (published.router.mode, published.router_weights) {
        (Routing::Uniform, None) => FusionRouting::Uniform { top_k },
        (Routing::Token, Some(weight)) => FusionRouting::Token {
            top_k,
            sha256: write_weight(directory, "router.safetensors", weight)?,
        },
        _ => return Err(invalid()),
    };
    let loop_cfg = published.loop_config;
    let loop_sha = published
        .loop_weights
        .map(|weight| write_weight(directory, "loop.safetensors", weight))
        .transpose()?;
    let messages = request.messages.unwrap_or_else(|| {
        vec![FusionMessage {
            role: FusionRole::User,
            content: request.prompt.unwrap_or_default(),
        }]
    });
    let model_files_digest =
        decode(published.composition.envelope["manifest"]["base"]["backbone_sha256"].clone())?;
    Ok(FusionGeneration {
        model_files_digest,
        experts,
        router,
        loop_config: FusionLoop {
            start: loop_cfg.start,
            end: loop_cfg.end,
            passes: loop_cfg.passes,
            sha256: loop_sha,
        },
        messages,
        max_new_tokens: request.max_new_tokens.unwrap_or(64),
        max_length: request.max_length.unwrap_or(256),
        stream: request.stream,
        use_cache: request.use_cache,
    })
}

fn execute(work: Work) -> ApiResult<Value> {
    let Work {
        mut config,
        profile,
        published,
        request,
        mut governor,
        ledger,
        cancel,
        events,
    } = work;
    let root = kvalah_platform::private_tempdir().map_err(|_| unavailable())?;
    let directory = root.path().join("composition");
    fs::create_dir(&directory).map_err(|_| unavailable())?;
    let hash = published.composition.hash;
    let args = stage(published, request, &directory)?;
    config.test_worker_dir = Some(root.path().to_owned());
    if cancel.is_cancelled() {
        return Err(stopped());
    }
    let lease = Lease::take(&profile, Workload::Inference).map_err(|e| {
        ApiError::blocked(if e.kind() == io::ErrorKind::WouldBlock {
            "RESOURCE_BUSY"
        } else {
            "RESOURCE_QUIESCENCE_UNCONFIRMED"
        })
    })?;
    let started = Instant::now();
    if !governor
        .decide(moment(started), Phase::Preflight, false, None)
        .run
    {
        lease.quiesced().map_err(|_| unavailable())?;
        return Err(paused());
    }
    let worker = Supervisor::spawn(config).map_err(python_error)?;
    let result = run(
        &worker,
        &directory,
        &args,
        &cancel,
        &events,
        &mut governor,
        started,
    );
    let cleanup = worker.shutdown(Duration::from_secs(2));
    governor.settle_local_elapsed(moment(started));
    if governor.budget_fault() {
        return Err(unavailable());
    }
    cleanup.map_err(|_| ApiError::blocked("RESOURCE_QUIESCENCE_UNCONFIRMED"))?;
    lease
        .quiesced()
        .map_err(|_| ApiError::blocked("RESOURCE_QUIESCENCE_UNCONFIRMED"))?;
    if let Ok(mut ledger) = ledger.lock() {
        *ledger = governor.ledger().clone();
    }
    let mut result = result?;
    result["hash"] = json!(hash);
    result["runtime_mode"] = json!("synthetic_cpu_fixture");
    Ok(result)
}

fn run(
    worker: &Supervisor,
    path: &Path,
    args: &FusionGeneration,
    cancel: &CancellationToken,
    events: &mpsc::Sender<Value>,
    governor: &mut Governor,
    started: Instant,
) -> ApiResult<Value> {
    let mut request = worker
        .begin_fusion_generation(path, args)
        .map_err(python_error)?;
    let mut previous = 0;
    loop {
        let now = moment(started);
        governor.account(
            now,
            now.monotonic_ms.saturating_sub(previous),
            0,
            0,
            0,
            None,
        );
        previous = now.monotonic_ms;
        if cancel.is_cancelled() {
            return Err(stopped());
        }
        if started.elapsed() >= DEADLINE {
            return Err(python_error(kvalah_python::Error::new("SIDECAR_TIMEOUT")));
        }
        for event in worker.take_events() {
            match event["type"].as_str() {
                Some("permit_request") => {
                    let step = event["step"].as_u64().ok_or_else(invalid)?;
                    if !governor
                        .decide(
                            now,
                            if step == 0 {
                                Phase::Admission
                            } else {
                                Phase::Compute
                            },
                            false,
                            None,
                        )
                        .run
                    {
                        return Err(paused());
                    }
                    request.permit_step(step).map_err(python_error)?;
                }
                Some("fusion_text") if args.stream => {
                    events.try_send(json!({"type":"text","text":event["text"],"generated_tokens":event["generated_tokens"]}))
                        .map_err(|_| stopped())?;
                }
                _ => {}
            }
        }
        if let Some(reply) = request.try_reply() {
            return reply.map_err(python_error);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
