use super::{ApiError, ApiResult, App, Body, generation, settings};
use super::{offload_cache::DraftCache, offload_executor::Work};
use http_body_util::{BodyExt, Limited};
use hyper::{Request, Response, StatusCode, body::Incoming};
use kvalah_inference::{Failure as ProviderFailure, provider::Provider};
use kvalah_offload::queue::Subscriber;
use kvalah_offload::{
    Control, Error,
    delegation::{Budget, Call, CallReply, Failure, Model, Result, Task},
};
use kvalah_scheduler::Workload;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    io,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

pub(super) fn elapsed(stage: &'static str, start: Instant) {
    if std::env::var("KVALAH_OWNERSHIP_TRACE").as_deref() == Ok("1") {
        eprintln!(
            "{}",
            json!({"event":"offload_stage","stage":stage,"micros":start.elapsed().as_micros()})
        );
    }
}

const ENABLED: &str = "KVALAH_NATIVE_OFFLOAD";
const REQUEST_LIMIT: usize = 256 * 1024;
const RUN_LIMIT: Duration = Duration::from_secs(600);
const MODEL_LIMIT: Duration = Duration::from_secs(90);
const OUTPUT_LIMIT: usize = 32 * 1024;
static HTTP_REQUEST: AtomicU64 = AtomicU64::new(0);

pub(super) mod workspace;
pub(super) struct Offload {
    panel: Mutex<Option<Subscriber>>,
    pub(super) workspace: kvalah_offload::Workspace,
    pub(super) binding: String,
    budget: Budget,
    pending: Arc<Semaphore>,
    cache: Option<Mutex<DraftCache>>,
}

impl Offload {
    pub(super) fn open(root: &Path) -> io::Result<Option<Self>> {
        if std::env::var(ENABLED).ok().as_deref() != Some("1") {
            return Ok(None);
        }
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid local Offload configuration",
            )
        };
        let deny = match std::env::var("KVALAH_SECRET_DENY") {
            Ok(patterns) if patterns.len() <= 16 * 512 => {
                serde_json::from_str::<Vec<String>>(&patterns).unwrap_or_else(|_| {
                    patterns
                        .split(";;")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
            }
            Err(std::env::VarError::NotPresent) => Vec::new(),
            _ => return Err(invalid()),
        };
        let configured = |name, fallback| match std::env::var(name) {
            Ok(value) => value.parse::<u32>().map_err(|_| invalid()),
            Err(std::env::VarError::NotPresent) => Ok(fallback),
            Err(_) => Err(invalid()),
        };
        let budget = Budget::new(
            configured("KVALAH_OFFLOAD_CONTEXT_TOKENS", 4096)?,
            configured("KVALAH_OFFLOAD_MAX_TOKENS", 512)?,
        )
        .map_err(|_| invalid())?;
        let workspace = if super::offload_service::enabled() {
            kvalah_offload::Workspace::open_with_analysis_cache(root, &deny)
        } else {
            kvalah_offload::Workspace::open(root, &deny)
        }
        .map_err(|_| invalid())?;
        let binding = workspace.delegation_scope();
        Ok(Some(Self {
            workspace,
            binding,
            budget,
            panel: Mutex::new(None),
            pending: Arc::new(Semaphore::new(4)),
            cache: (super::offload_service::enabled()
                && std::env::var("KVALAH_OFFLOAD_CACHE_DRAFTS").ok().as_deref() == Some("1"))
            .then(Mutex::default),
        }))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RequestBody {
    workspace: String,
    task: Value,
    timeout_ms: u64,
}

pub(super) async fn delegate(
    app: Arc<App>,
    request: Request<Incoming>,
) -> ApiResult<Response<Body>> {
    let offload = app
        .offload
        .clone()
        .ok_or_else(|| ApiError::blocked("OFFLOAD_DISABLED"))?;
    let slot = offload
        .pending
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError {
            code: Some("OFFLOAD_OVERLOADED"),
            detail: Some("Local Offload request capacity is full.".into()),
            ..ApiError::new(StatusCode::TOO_MANY_REQUESTS, "srv.notFound")
        })?;
    let input = tokio::time::timeout(
        Duration::from_secs(5),
        Limited::new(request.into_body(), REQUEST_LIMIT).collect(),
    )
    .await
    .map_err(|_| ApiError::bad("srv.badJson"))?
    .map_err(|_| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "srv.fileTooBig"))?
    .to_bytes();
    let input: RequestBody =
        serde_json::from_slice(&input).map_err(|_| ApiError::bad("srv.badJson"))?;
    if input.workspace != offload.binding {
        return Err(ApiError {
            code: Some("OFFLOAD_WORKSPACE_MISMATCH"),
            ..ApiError::new(StatusCode::FORBIDDEN, "srv.badOrigin")
        });
    }
    if !(100..=RUN_LIMIT.as_millis() as u64).contains(&input.timeout_ms) {
        return Err(ApiError::bad("srv.badJson"));
    }
    let timeout = Duration::from_millis(input.timeout_ms);
    let control = Control::for_delegation(timeout);
    let stop = app.shutdown.child_token();
    let cancellation = {
        let control = control.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = stop.cancelled() => control.cancel(),
                () = tokio::time::sleep(timeout) => stop.cancel(),
            }
        })
    };
    let (sender, events) = mpsc::channel(2);
    let request_stop = stop.clone();
    tokio::spawn(async move {
        let started = Instant::now();
        let _slot = slot;
        let result = if let Some(executor) = &app.offload_executor {
            let subscriber = Subscriber {
                client: 0,
                request: HTTP_REQUEST.fetch_add(1, Ordering::Relaxed),
            };
            match Work::model(&app, input.task)
                .and_then(|(work, key)| executor.submit(subscriber, work, key, timeout, false))
            {
                Ok(ticket) => tokio::select! {
                    () = request_stop.cancelled() => Err(Error::Cancelled.into()),
                    result = ticket.result() => result,
                },
                Err(error) => Err(error),
            }
        } else {
            run(app, offload, input.task, &control, request_stop).await
        };
        cancellation.abort();
        let message = match result {
            Ok(result) => json!({"type":"result","result":result}),
            Err(error) => json!({"type":"error","code":error.code(),"message":error.message()}),
        };
        generation::send_terminal(&sender, message).await;
        elapsed("http_terminal_enqueued", started);
    });
    Ok(generation::stream_response(events, stop))
}

async fn run(
    app: Arc<App>,
    offload: Arc<Offload>,
    input: Value,
    control: &Control,
    stop: CancellationToken,
) -> Result<Value> {
    let task = Task::parse(input)?;
    let stored = settings_snapshot(&app)?;
    run_task(app, offload, task, stored, control, stop).await
}

pub(super) fn settings_snapshot(app: &App) -> Result<Value> {
    let runtime = app.runtime.lock().map_err(|_| Failure::ModelUnavailable)?;
    let fields = [
        "model",
        "provider",
        "baseUrl",
        "ollamaUrl",
        "apiKey",
        "_runtimePeer",
    ];
    let values: serde_json::Map<String, Value> = fields
        .into_iter()
        .filter_map(|name| {
            runtime
                .settings
                .get(name)
                .map(|value| (name.to_owned(), value.clone()))
        })
        .collect();
    let value = Value::Object(values);
    if serde_json::to_vec(&value)
        .map_err(|_| Failure::ModelUnavailable)?
        .len()
        > 16 * 1024
    {
        return Err(Failure::ModelUnavailable);
    }
    Ok(value)
}

pub(super) async fn run_task(
    app: Arc<App>,
    offload: Arc<Offload>,
    task: Task,
    stored: Value,
    control: &Control,
    stop: CancellationToken,
) -> Result<Value> {
    if task.deterministic() {
        let control = control.clone();
        return tokio::task::spawn_blocking(move || {
            offload.workspace.extract_records(task, &control)
        })
        .await
        .map_err(|_| Error::ReadFailed)?;
    }
    let cache_input = if offload.cache.is_some() && task.inline_only() {
        Some(serde_json::to_vec(&(&task, &stored)).map_err(|_| Failure::InvalidTask)?)
    } else {
        None
    };
    let prepared = {
        let offload = Arc::clone(&offload);
        let control = control.clone();
        tokio::task::spawn_blocking(move || offload.workspace.prepare_delegation(task, &control))
            .await
            .map_err(|_| Error::ReadFailed)??
    };
    control.check()?;
    let mut model = local_model(app, stored, stop)?;
    let limits = model.guarded_limits().await?;
    let context = offload.budget.context_tokens.min(
        limits
            .context_tokens
            .unwrap_or(offload.budget.context_tokens),
    );
    let budget = Budget::new(context, offload.budget.output_tokens)?;
    model.exact = limits.llama_tokenizer;
    let cache_key = cache_input
        .zip(limits.catalog_digest.as_deref())
        .map(|(input, digest)| {
            let mut hash = Sha256::new();
            hash.update(b"kvalah-offload-draft/7:proof-v2");
            hash.update(offload.binding.as_bytes());
            hash.update(digest.as_bytes());
            hash.update([u8::from(limits.llama_tokenizer)]);
            hash.update(budget.context_tokens.to_le_bytes());
            hash.update(budget.output_tokens.to_le_bytes());
            hash.update(input);
            hash.finalize().into()
        });
    if let (Some(cache), Some(key)) = (&offload.cache, cache_key) {
        control.check()?;
        if let Some(result) = cache
            .lock()
            .ok()
            .and_then(|mut cache| cache.get(key, Instant::now()))
        {
            return Ok(result);
        }
    }
    let result = offload
        .workspace
        .execute_delegation(prepared, &mut model, budget, control)
        .await?;
    if let (Some(cache), Some(key)) = (&offload.cache, cache_key) {
        let usable_identity = match model.guarded_limits().await {
            Ok(value) => {
                value.catalog_digest == limits.catalog_digest
                    && value.context_tokens == limits.context_tokens
                    && value.llama_tokenizer == limits.llama_tokenizer
            }
            Err(Failure::QuiescenceUnconfirmed) => return Err(Failure::QuiescenceUnconfirmed),
            Err(_) if model.stop.is_cancelled() => return Err(Error::Cancelled.into()),
            Err(_) => false,
        };
        control.check()?;
        if usable_identity && let Ok(mut cache) = cache.lock() {
            cache.put(key, &result, Instant::now());
        }
    }
    Ok(result)
}

/// Reconcile only an actual retained provider generation. No model calls,
/// health-only recovery, deadline extension or resubmission of the old job.
pub(super) async fn reconcile(app: Arc<App>) -> bool {
    use crate::ownership::{Lease, retained_execution};
    let Ok(Some(previous)) = retained_execution(&app.profile) else {
        return false;
    };
    let Ok(stored) = settings_snapshot(&app) else {
        return false;
    };
    let Ok(local) = local_model(app.clone(), stored, app.shutdown.child_token()) else {
        return false;
    };
    if !generation::confirm_quiescence(&local.provider, previous.recovery()).await {
        return false;
    }
    Lease::take_reconciled(&app.profile, Workload::AgentTask, previous)
        .and_then(Lease::quiesced)
        .is_ok()
}

pub(super) async fn reserve(
    app: Arc<App>,
    stop: CancellationToken,
) -> Result<crate::ownership::Lease> {
    let provider = local_model(app.clone(), settings_snapshot(&app)?, stop)?;
    // The reservation can never dispatch work. Actual generation still goes
    // through the normal provider ownership and durable lifecycle.
    provider.permit().await
}

fn local_model(app: Arc<App>, stored: Value, stop: CancellationToken) -> Result<LocalModel> {
    let name = stored["model"]
        .as_str()
        .filter(|m| !m.is_empty() && m.len() <= 400 && !m.starts_with("fusion:"))
        .ok_or(Failure::ModelUnavailable)?
        .to_owned();
    let mut endpoint = settings::endpoint(&stored);
    endpoint.local_only = true;
    let base = endpoint.base.clone();
    let provider = Provider::open(endpoint).map_err(|_| Failure::ModelUnavailable)?;
    Ok(LocalModel {
        app,
        base,
        provider,
        name,
        stop,
        exact: false,
    })
}

fn map_provider(error: ProviderFailure) -> Failure {
    match error {
        ProviderFailure::ModelCancelled => Error::Cancelled.into(),
        ProviderFailure::ModelTimeout => Failure::ModelTimeout,
        ProviderFailure::ModelStreamInterrupted => Failure::ModelInterrupted,
        ProviderFailure::ModelOutputLimit => Failure::ModelOutputLimit,
        _ => Failure::ModelUnavailable,
    }
}

pub(super) fn map_authority(error: ApiError) -> Failure {
    if std::env::var_os("KVALAH_ADMISSION_TRACE").is_some() {
        let reason = error.detail.as_deref().and_then(|detail| {
            let reason = detail.strip_prefix("Governor: Some(")?.strip_suffix(')')?;
            reason
                .bytes()
                .all(|b| b.is_ascii_alphabetic())
                .then_some(reason)
        });
        eprintln!(
            "{}",
            json!({"event":"offload_authority","code":error.code,"reason":reason})
        );
    }
    match error.code {
        Some("RESOURCE_BUSY") => Failure::ResourceBusy,
        Some("RESOURCE_QUIESCENCE_UNCONFIRMED") => Failure::QuiescenceUnconfirmed,
        Some("MODEL_CANCELLED") => Error::Cancelled.into(),
        _ => Failure::ResourceDenied,
    }
}

struct LocalModel {
    app: Arc<App>,
    base: String,
    provider: Provider,
    name: String,
    stop: CancellationToken,
    exact: bool,
}

impl LocalModel {
    fn input(&self, call: Call) -> Result<Value> {
        let mut input = json!({
            "model":self.name,
            "messages":[{"role":"system","content":call.system},{"role":"user","content":call.user}],
            "options":{"context":call.context_tokens,"maxTokens":call.max_tokens,"temperature":0},
            "responseTimeoutMinutes":2,
        });
        if let Some(format) = call.schema {
            input["format"] = serde_json::from_str(format).map_err(|_| Failure::ModelResponse)?;
        }
        Ok(input)
    }

    async fn permit(&self) -> Result<crate::ownership::Lease> {
        let start = Instant::now();
        let result = self.admitted_permit().await;
        elapsed(
            if result.is_ok() {
                "permit"
            } else {
                "permit_denied"
            },
            start,
        );
        result
    }

    async fn admitted_permit(&self) -> Result<crate::ownership::Lease> {
        self.app
            .compute
            .check_offload_admission(&self.app)
            .await
            .map_err(map_authority)?;
        let lease = generation::provider_permit(
            &self.app,
            &self.base,
            &self.provider,
            &self.stop,
            Workload::AgentTask,
        )
        .await
        .map_err(map_authority)?
        .ok_or(Failure::ResourceDenied)?;
        if let Err(error) = self.app.compute.check_offload_admission(&self.app).await {
            lease
                .quiesced()
                .map_err(|_| Failure::QuiescenceUnconfirmed)?;
            return Err(map_authority(error));
        }
        Ok(lease)
    }

    // Only read-only provider catalog/description endpoints. Gate even
    // discovery before contacting a local runtime while another lane owns it.
    async fn guarded_limits(&self) -> Result<kvalah_inference::provider::LocalModelLimits> {
        let permit = self.permit().await?;
        let result = tokio::select! {
            biased;
            ()=self.stop.cancelled()=>Err(Error::Cancelled.into()),
            r=self.provider.local_model_limits(&self.name)=>r.map_err(map_provider),
        };
        permit
            .quiesced()
            .map_err(|_| Failure::QuiescenceUnconfirmed)?;
        result
    }

    async fn counted(&self, call: &Call) -> Result<Option<usize>> {
        if !self.exact {
            return Ok(None);
        }
        let mut input = json!({
            "model":self.name,
            "messages":[{"role":"system","content":call.system},{"role":"user","content":call.user}],
        });
        if let Some(format) = call.schema {
            input["format"] = serde_json::from_str(format).map_err(|_| Failure::Tokenizer)?;
        }
        let mut permit = self.permit().await?;
        permit
            .start_meter()
            .map_err(|_| Failure::QuiescenceUnconfirmed)?;
        let result = tokio::select! {
            () = self.stop.cancelled() => Err(Error::Cancelled.into()),
            r = self.provider.count_local_llama_prompt(&input) => r.map(Some).map_err(|_| Failure::Tokenizer),
        };
        permit
            .quiesced()
            .map_err(|_| Failure::QuiescenceUnconfirmed)?;
        result
    }

    async fn wait_for_revoked_admission(&self) -> Failure {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if let Err(error) = self.app.compute.check_offload_admission(&self.app).await {
                return map_authority(error);
            }
        }
    }

    async fn generate(&self, call: Call) -> Result<CallReply> {
        let input = self.input(call)?;
        let mut lease = self.permit().await?;
        lease
            .start_meter()
            .map_err(|_| Failure::QuiescenceUnconfirmed)?;
        let child = self.stop.child_token();
        let (tx, rx) = mpsc::channel(8);
        let started = Instant::now();
        let mut stopped = None;
        let (dispatch, response) = {
            let mut work = std::pin::pin!(async {
                tokio::join!(
                    generation::generate_owned(
                        &self.provider,
                        &input,
                        &child,
                        tx,
                        Some(&mut lease)
                    ),
                    collect(rx, started)
                )
            });
            tokio::select! {
                result = &mut work => result,
                () = tokio::time::sleep(MODEL_LIMIT) => {
                    stopped = Some(Failure::ModelTimeout);
                    child.cancel();
                    work.await
                }
                denied = self.wait_for_revoked_admission() => {
                    stopped = Some(denied);
                    child.cancel();
                    work.await
                }
            }
        };
        elapsed("provider_collect", started);
        let (result, state) = dispatch.map_err(map_authority)?;
        let settlement = Instant::now();
        if !generation::settle_provider(Some(lease), &self.provider, state)
            .await
            .map_err(|_| Failure::QuiescenceUnconfirmed)?
        {
            return Err(Failure::QuiescenceUnconfirmed);
        }
        elapsed("settle_confirmed", settlement);
        if let Some(reason) = stopped {
            return Err(reason);
        }
        match response {
            Err(error @ (Failure::ModelResponse | Failure::ModelOutputLimit)) => Err(error),
            other => {
                result.map_err(map_provider)?;
                other
            }
        }
    }
}

impl Model for LocalModel {
    fn name(&self) -> &str {
        &self.name
    }

    fn count_prompt(&mut self, call: &Call) -> impl Future<Output = Result<Option<usize>>> + Send {
        self.counted(call)
    }

    fn complete(&mut self, call: Call) -> impl Future<Output = Result<CallReply>> + Send {
        self.generate(call)
    }
}

async fn collect(mut rx: mpsc::Receiver<Value>, started: Instant) -> Result<CallReply> {
    let mut output = String::new();
    let mut ttft = None;
    let mut terminal = None;
    while let Some(event) = rx.recv().await {
        match event["type"].as_str() {
            Some("content") => {
                let text = event["text"].as_str().unwrap_or_default();
                if terminal.is_some() {
                    return Err(Failure::ModelResponse);
                }
                if output.len().saturating_add(text.len()) > OUTPUT_LIMIT {
                    return Err(Failure::ModelOutputLimit);
                }
                if !text.is_empty() {
                    ttft.get_or_insert_with(|| started.elapsed().as_millis() as u64);
                    output.push_str(text);
                }
            }
            Some("tool_calls") => return Err(Failure::ModelResponse),
            Some("done") if terminal.is_none() => terminal = Some(event),
            Some("done") => return Err(Failure::ModelResponse),
            _ => {}
        }
    }
    let done = terminal.ok_or(Failure::ModelInterrupted)?;
    let length_limited = done["reason"] == "length";
    if !length_limited && (done["reason"] != "stop" || output.trim().is_empty()) {
        return Err(Failure::ModelResponse);
    }
    let count = |key| {
        done["stats"][key]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
    };
    Ok(CallReply {
        text: output,
        input_tokens: count("promptTokens"),
        output_tokens: count("tokens"),
        ttft_ms: ttft,
        length_limited,
    })
}
