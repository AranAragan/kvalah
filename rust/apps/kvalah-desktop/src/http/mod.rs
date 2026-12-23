//! Direct loopback Desktop API. The Electron shell owns only the renderer and OS dialogs.
mod accept;
mod agent;
mod agent_children;
mod attachments;
mod chats;
mod compute;
#[cfg(all(windows, feature = "memory-transfer-lab"))]
pub(crate) use compute::physical::pair::{SANDBOX_WORKER, fragment_sandbox_worker};
mod devices;
mod generation;
mod history;
mod hybrid;
mod i18n;
mod offload;
mod offload_cache;
mod offload_executor;
mod offload_service;
mod project_scope;
pub(super) mod settings;
mod turn_profile;

use http_body_util::{BodyExt, Full, Limited, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
};
use hyper_util::rt::TokioIo;
use kvalah_agent::store::{ChatMetadata, ChatStore};
use kvalah_inference::{
    Failure, MAX_RESPONSE_MINUTES,
    provider::{Endpoint, Kind, Provider},
};
use kvalah_storage::Directory;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    convert::Infallible,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

type Body = UnsyncBoxBody<Bytes, Infallible>;
type ApiResult<T> = Result<T, ApiError>;

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    key: &'static str,
    code: Option<&'static str>,
    parameter: Option<(&'static str, u32)>,
    detail: Option<String>,
    diagnostics: Option<Value>,
}

impl ApiError {
    fn bad(key: &'static str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, key)
    }
    fn internal() -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "srv.internal")
    }
    fn store_failed() -> Self {
        Self {
            code: Some("DESKTOP_STORE_FAILED"),
            ..Self::internal()
        }
    }
    fn new(status: StatusCode, key: &'static str) -> Self {
        Self {
            status,
            key,
            code: None,
            parameter: None,
            detail: None,
            diagnostics: None,
        }
    }
    fn parameter(mut self, name: &'static str, value: u32) -> Self {
        self.parameter = Some((name, value));
        self
    }
    fn blocked(code: &'static str) -> Self {
        let key = if code == "RESOURCE_QUIESCENCE_UNCONFIRMED" {
            "srv.resourceQuiescence"
        } else {
            "srv.notFound"
        };
        Self {
            code: Some(code),
            ..Self::new(StatusCode::CONFLICT, key)
        }
    }
    fn model(failure: Failure, minutes: u32) -> Self {
        let (key, code) = match failure {
            Failure::ModelCancelled => ("srv.replyStopped", "MODEL_CANCELLED"),
            Failure::ModelTimeout => ("srv.timeout", "MODEL_TIMEOUT"),
            Failure::ModelConnectionLost => ("srv.modelConnect", "MODEL_CONNECTION_LOST"),
            Failure::ModelProviderError => ("srv.modelRejected", "MODEL_PROVIDER_ERROR"),
            Failure::ModelStreamInterrupted => ("srv.streamBroken", "MODEL_STREAM_INTERRUPTED"),
            Failure::ModelOutputLimit => ("history.recordBudget", "HISTORY_OUTPUT_LIMIT"),
            Failure::InvalidSettings => ("srv.badProvider", "INVALID_SETTINGS"),
            Failure::InvalidModelRequest => ("srv.modelRejected", "INVALID_MODEL_REQUEST"),
        };
        Self {
            code: Some(code),
            ..Self::bad(key).parameter("minutes", minutes)
        }
    }
    fn catalogue(failure: Failure) -> Self {
        let (status, key, code) = match failure {
            Failure::ModelConnectionLost => (
                StatusCode::SERVICE_UNAVAILABLE,
                "srv.modelConnect",
                "MODEL_CATALOG_UNREACHABLE",
            ),
            Failure::ModelTimeout => (
                StatusCode::GATEWAY_TIMEOUT,
                "srv.modelCatalogue",
                "MODEL_CATALOG_TIMEOUT",
            ),
            _ => (
                StatusCode::BAD_GATEWAY,
                "srv.modelCatalogue",
                "MODEL_CATALOG_ERROR",
            ),
        };
        Self {
            code: Some(code),
            ..Self::new(status, key)
        }
    }
    fn message(&self, app: &App) -> String {
        if let Some(detail) = &self.detail {
            return detail.clone();
        }
        let lang = app.language();
        let message = app.i18n.get(&lang, self.key);
        if let Some((name, value)) = self.parameter {
            message.replace(&format!("{{{name}}}"), &value.to_string())
        } else {
            message.to_owned()
        }
    }
    fn json(self, app: &App) -> Response<Body> {
        let mut result = json!({"error":self.message(app)});
        if let Some(code) = self.code {
            result["code"] = json!(code)
        }
        if let Some(diagnostics) = self.diagnostics {
            result["diagnostics"] = diagnostics;
        }
        response(self.status, result)
    }
}

struct Runtime {
    chats: Vec<ChatMetadata>,
    archives: Vec<ChatMetadata>,
    history: history::Progress,
    dirty_chat: Option<history::Pending>,
    turns: std::collections::VecDeque<generation::TurnStatus>,
    settings: Value,
    active: Option<generation::Run>,
    approvals: HashMap<String, generation::Approval>,
    closing: bool,
}

struct App {
    runtime: Mutex<Runtime>,
    _writer: std::fs::File,
    store: ChatStore,
    configured_provider: Mutex<Option<(Endpoint, Provider)>>,
    inventory: Arc<kvalah_agent::inventory::Inventory>,
    devices: OnceLock<devices::Devices>,
    compute: compute::DesktopCompute,
    offload: Option<Arc<offload::Offload>>,
    offload_executor: Option<Arc<offload_executor::Executor>>,
    upload_jobs: Arc<tokio::sync::Semaphore>,
    history_slots: Arc<tokio::sync::Semaphore>,
    data: Directory,
    profile: PathBuf,
    workspace: PathBuf,
    public: PathBuf,
    i18n: i18n::Translations,
    version: String,
    address: std::net::SocketAddr,
    origin: String,
    token: String,
    epoch: String,
    local_workspace: bool,
    registered_workspace: bool,
    shutdown: CancellationToken,
}

impl App {
    fn configured_provider(&self, endpoint: Endpoint) -> Result<Provider, Failure> {
        let mut cached = self
            .configured_provider
            .lock()
            .expect("configured provider");
        if let Some((previous, provider)) = cached.as_ref()
            && *previous == endpoint
        {
            return Ok(provider.clone());
        }
        *cached = None;
        let provider = Provider::open(endpoint.clone())?;
        *cached = Some((endpoint, provider.clone()));
        Ok(provider)
    }

    fn language(&self) -> String {
        self.runtime.lock().expect("Desktop state").settings["language"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| "ru".into())
    }
    fn text(&self, key: &str) -> String {
        self.i18n.get(&self.language(), key).to_owned()
    }
}

fn clock() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("secure randomness unavailable"))?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|b| {
            [
                DIGITS[(b >> 4) as usize] as char,
                DIGITS[(b & 15) as usize] as char,
            ]
        })
        .collect()
}

fn id() -> ApiResult<String> {
    let mut bytes = random::<16>().map_err(|_| ApiError::internal())?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok([
        &bytes[..4],
        &bytes[4..6],
        &bytes[6..8],
        &bytes[8..10],
        &bytes[10..],
    ]
    .map(hex)
    .join("-"))
}

fn full(status: StatusCode, kind: &'static str, data: impl Into<Bytes>) -> Response<Body> {
    let mut response = Response::new(Full::new(data.into()).boxed_unsync());
    *response.status_mut() = status;
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static(kind),
    );
    response
}

fn response(status: StatusCode, data: Value) -> Response<Body> {
    full(status, "application/json; charset=utf-8", data.to_string())
}

fn ok(data: Value) -> Response<Body> {
    response(StatusCode::OK, data)
}

async fn body(req: Request<Incoming>) -> ApiResult<Value> {
    let bytes = Limited::new(req.into_body(), 32 << 20)
        .collect()
        .await
        .map_err(|_| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "srv.fileTooBig"))?
        .to_bytes();
    let data: Value = serde_json::from_slice(&bytes).map_err(|_| ApiError::bad("srv.badJson"))?;
    if !data.is_object() {
        return Err(ApiError::bad("srv.badJson"));
    }
    Ok(data)
}

fn valid_token(value: Option<&hyper::header::HeaderValue>, expected: &str) -> bool {
    value.is_some_and(|token| {
        token.as_bytes().len() == expected.len()
            && bool::from(token.as_bytes().ct_eq(expected.as_bytes()))
    })
}

async fn dispatch(app: Arc<App>, req: Request<Incoming>) -> Result<Response<Body>, Infallible> {
    let profile = if req.method() == Method::POST && req.uri().path() == "/api/chat" {
        turn_profile::TurnProfile::enabled()
    } else {
        turn_profile::TurnProfile::default()
    };
    let authentication = profile.now();
    let authority = app.address.to_string();
    let alternate = format!("localhost:{}", app.address.port());
    let host = req
        .headers()
        .get(hyper::header::HOST)
        .and_then(|v| v.to_str().ok());
    let local_origin = format!("http://{alternate}");
    let api = req.uri().path().starts_with("/api/");
    let mutation = matches!(*req.method(), Method::POST | Method::DELETE);
    let is_origin = req
        .headers()
        .get(hyper::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|value| value == app.origin || value == local_origin);
    let outcome = if host != Some(authority.as_str()) && host != Some(alternate.as_str()) {
        Err(ApiError::new(StatusCode::FORBIDDEN, "Invalid host"))
    } else if api && !valid_token(req.headers().get("x-local-token"), &app.token) {
        Err(ApiError::new(StatusCode::FORBIDDEN, "srv.sessionExpired"))
    } else if api && mutation && !is_origin {
        Err(ApiError::new(StatusCode::FORBIDDEN, "srv.badOrigin"))
    } else {
        profile.finished("authentication", authentication);
        route(app.clone(), req, profile).await
    };
    let mut reply = outcome.unwrap_or_else(|error| error.json(&app));
    for (key, value) in [
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        (
            "content-security-policy",
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; media-src 'self' blob:; frame-ancestors 'none'; base-uri 'none'",
        ),
        ("cache-control", "no-store"),
        ("x-kvalah-backend", "rust"),
    ] {
        reply
            .headers_mut()
            .insert(key, hyper::header::HeaderValue::from_static(value));
    }
    Ok(reply)
}

fn query(uri: &hyper::Uri, name: &str) -> Option<String> {
    url::form_urlencoded::parse(uri.query()?.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

async fn route(
    app: Arc<App>,
    req: Request<Incoming>,
    profile: turn_profile::TurnProfile,
) -> ApiResult<Response<Body>> {
    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    if app.local_workspace
        && ((!app.registered_workspace
            && path.starts_with("/api/compute/v2/")
            && path != "/api/compute/v2/state")
            || (path.starts_with("/api/devices") && method != Method::GET))
    {
        return Err(ApiError::blocked("LOCAL_WORKSPACE_CAPABILITY"));
    }
    match (&method, path.as_str()) {
        (&Method::GET, "/api/workspace/offload") => offload::workspace::status(&app).await,
        (&Method::POST, "/api/workspace/offload/run") => offload::workspace::run(app, req).await,
        (&Method::POST, "/api/workspace/offload/cancel") => {
            offload::workspace::cancel(app, req).await
        }
        (&Method::POST, "/api/offload/v1/delegate") => offload::delegate(app, req).await,
        (&Method::GET, "/api/workspace/session") => Ok(ok(json!({
            "protocol": 1, "epoch": app.epoch,
            "mode": if app.registered_workspace {"registered_storage"} else if app.local_workspace {"local_chat"} else {"native_preview"},
            "capabilities": app.compute.workspace_capabilities(app.registered_workspace).await
        }))),
        (&Method::GET, "/api/workspace/composer-draft") if app.local_workspace => {
            tokio::task::spawn_blocking(move || {
                ok(json!({"epoch": app.epoch, "draft": history::composer_draft(&app)}))
            })
            .await
            .map_err(|_| ApiError::internal())
        }
        (&Method::POST, "/api/workspace/composer-draft") if app.local_workspace => {
            let request = body(req).await?;
            tokio::task::spawn_blocking(move || history::save_composer_draft(&app, &request))
                .await
                .map_err(|_| ApiError::internal())?
        }
        (&Method::POST, "/api/workspace/profile-plan") if app.local_workspace => {
            let selection = serde_json::from_value(body(req).await?)
                .map_err(|_| ApiError::bad("srv.badJson"))?;
            tokio::task::spawn_blocking(move || {
                compute::profile_plan::inspect(selection).map(|report| ok(json!(report)))
            })
            .await
            .map_err(|_| ApiError::internal())?
        }
        (&Method::POST, "/api/workspace/profile-verify") if app.local_workspace => {
            let request = serde_json::from_value(body(req).await?)
                .map_err(|_| ApiError::bad("srv.badJson"))?;
            tokio::task::spawn_blocking(move || {
                compute::registered::verify(request)
                    .map(|result| ok(json!(result)))
                    .map_err(|error| {
                        let code = match error.to_string().as_str() {
                            "PROFILE_WRITER_BUSY" => "PROFILE_WRITER_BUSY",
                            "PROFILE_WORKER_BUSY" => "PROFILE_WORKER_BUSY",
                            "PROFILE_APPROVAL_STALE" => "PROFILE_APPROVAL_STALE",
                            _ => "PROFILE_VERIFICATION_UNAVAILABLE",
                        };
                        ApiError::blocked(code)
                    })
            })
            .await
            .map_err(|_| ApiError::internal())?
        }
        (&Method::GET, "/api/workspace/host") => {
            let activity = kvalah_platform::host_activity();
            let at = clock();
            Ok(ok(json!({"source":activity.source,"at_ms":at,
                "on_battery":activity.on_battery.value(),
                "power_status":activity.on_battery.status(at, 2_000),
                "battery_percentage":activity.battery_percent.value(),
                "idle_seconds":activity.idle_seconds.value(),
                "game_status":activity.game.status(at, 2_000)})))
        }
        (&Method::GET, "/api/workspace/turn") => {
            let request = query(req.uri(), "requestId").unwrap_or_default();
            let runtime = app.runtime.lock().expect("Desktop state");
            Ok(ok(
                json!({"epoch":app.epoch,"turn":runtime.turns.iter().find(|turn|turn.request == request)}),
            ))
        }
        (&Method::GET, "/api/workspace/pending") => Ok(history::pending(&app)),
        (&Method::GET, "/api/workspace/research") => Ok(ok(app.compute.research_view(&app).await)),
        (&Method::GET, "/api/workspace/approval") if app.local_workspace => {
            let uri = req.uri();
            generation::approval_details(
                &app,
                &query(uri, "epoch").unwrap_or_default(),
                &query(uri, "chatId").unwrap_or_default(),
                &query(uri, "runId").unwrap_or_default(),
                &query(uri, "id").unwrap_or_default(),
                query(uri, "offset")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_default(),
            )
        }
        (&Method::POST, "/api/workspace/exit") if app.local_workspace => {
            tokio::task::spawn_blocking(move || history::prepare_exit(&app))
                .await
                .map_err(|_| ApiError::internal())?
        }
        (&Method::GET, "/api/workspace/save") => {
            let chat = query(req.uri(), "chatId").unwrap_or_default();
            let revision = query(req.uri(), "expectedRevision").unwrap_or_default();
            let epoch = query(req.uri(), "epoch");
            tokio::task::spawn_blocking(move || {
                history::saved(&app, epoch.as_deref(), &chat, &revision, false)
            })
            .await
            .map_err(|_| ApiError::internal())?
        }
        (&Method::POST, "/api/workspace/save") => {
            let request = body(req).await?;
            tokio::task::spawn_blocking(move || {
                history::saved(
                    &app,
                    request["epoch"].as_str(),
                    request["chatId"].as_str().unwrap_or_default(),
                    request["expectedRevision"].as_str().unwrap_or_default(),
                    true,
                )
            })
            .await
            .map_err(|_| ApiError::internal())?
        }
        (&Method::GET, "/api/state") => {
            let runtime = app.runtime.lock().expect("Desktop state");
            let chats = history::page(&runtime.chats, 0);
            let active: Vec<_> = runtime
                .active
                .iter()
                .map(|run| json!({"id":run.id,"chatId":run.chat}))
                .collect();
            Ok(ok(
                json!({"app":"kvalah","version":app.version,"chats":chats,"settings":settings::public(&runtime.settings),
                "history":runtime.history.document(runtime.chats.len()),
                "platform": if cfg!(target_os="macos") {"darwin"} else if cfg!(windows) {"win32"} else {std::env::consts::OS},
                "active":active}),
            ))
        }
        (&Method::GET, "/api/chats/catalog" | "/api/trash") => {
            let offset = query(req.uri(), "offset")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            let version = query(req.uri(), "revision").and_then(|value| value.parse().ok());
            let filter = query(req.uri(), "q").unwrap_or_default();
            history::listing(&app, offset, version, path == "/api/trash", &filter)
        }
        (&Method::GET, "/api/chats/get" | "/api/export" | "/api/project") => {
            let key = if path == "/api/project" {
                "chatId"
            } else {
                "id"
            };
            let id = query(req.uri(), key).unwrap_or_default();
            let permit = history::slot(&app)?;
            tokio::task::spawn_blocking(move || {
                chats::read(&app, &path, &id).map(|response| history::retain_slot(response, permit))
            })
            .await
            .map_err(|_| ApiError::internal())?
        }
        (_, "/api/workspace/gguf") => devices::managed_gguf(app, method, "", req).await,
        _ if path.starts_with("/api/workspace/gguf/") => {
            devices::managed_gguf(app, method, &path["/api/workspace/gguf/".len()..], req).await
        }
        (_, "/api/workspace/peers") => devices::workspace_peers(app, method, req).await,
        (_, "/api/devices") => devices::handle(app, method, "", req).await,
        _ if path.starts_with("/api/devices/") => {
            devices::handle(app, method, &path["/api/devices".len()..], req).await
        }
        (&Method::GET, "/api/system/storage") => {
            let inventory = app.inventory.clone();
            let observed = tokio::task::spawn_blocking(move || inventory.get())
                .await
                .map_err(|_| ApiError::internal())?
                .map_err(|_| ApiError::internal())?;
            Ok(ok(observed))
        }
        (&Method::POST, "/api/upload" | "/api/workspace/upload") => {
            let permit = app
                .upload_jobs
                .clone()
                .try_acquire_owned()
                .map_err(|_| ApiError::blocked("UPLOAD_BUSY"))?;
            let history_permit = history::slot(&app)?;
            if path == "/api/workspace/upload" {
                if !app.local_workspace {
                    return Err(ApiError::blocked("LOCAL_WORKSPACE_CAPABILITY"));
                }
                let key = query(req.uri(), "chatId").unwrap_or_default();
                let name = query(req.uri(), "name").unwrap_or_default();
                let mime = query(req.uri(), "mime").unwrap_or_default();
                {
                    let runtime = app.runtime.lock().expect("Desktop state");
                    if runtime.closing {
                        return Err(ApiError::blocked("WORKSPACE_EXIT_PREPARED"));
                    }
                    chats::index(&runtime, &key)?;
                }
                let bytes = Limited::new(req.into_body(), attachments::INPUT_LIMIT)
                    .collect()
                    .await
                    .map_err(|_| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "srv.fileTooBig"))?
                    .to_bytes();
                return tokio::task::spawn_blocking(move || {
                    let _ownership = (permit, history_permit);
                    let upload = attachments::prepare_raw(&name, &mime, bytes)?;
                    chats::upload(&app, &key, upload)
                })
                .await
                .map_err(|_| ApiError::internal())?;
            }
            let input = body(req).await?;
            let key = input["chatId"].as_str().unwrap_or_default().to_owned();
            {
                let runtime = app.runtime.lock().expect("Desktop state");
                chats::index(&runtime, &key)?;
            }
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let _history_permit = history_permit;
                let upload = attachments::prepare(&input)?;
                chats::upload(&app, &key, upload)
            })
            .await
            .map_err(|_| ApiError::internal())?
        }
        (
            &Method::POST,
            "/api/chats" | "/api/rename" | "/api/chats/delete" | "/api/chats/restore"
            | "/api/project/open" | "/api/project/rules" | "/api/project/undo",
        ) => {
            let input = body(req).await?;
            let permit = history::slot(&app)?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                chats::mutate(&app, &path, input)
            })
            .await
            .map_err(|_| ApiError::internal())?
        }
        (&Method::POST, "/api/settings" | "/api/language") => {
            let request = body(req).await?;
            let mut runtime = app.runtime.lock().expect("Desktop state");
            let next = if path == "/api/settings" {
                settings::update(&runtime.settings, &request, &app.workspace)?
            } else {
                let lang = request["language"]
                    .as_str()
                    .filter(|v| i18n::LANGUAGES.contains(v))
                    .ok_or_else(|| ApiError::bad("srv.badLanguage"))?;
                let mut next = runtime.settings.clone();
                next["language"] = json!(lang);
                next["languageSource"] = json!(if request["source"] == "user" {
                    "user"
                } else {
                    "auto"
                });
                next
            };
            app.store
                .save_settings(&next)
                .map_err(|_| ApiError::internal())?;
            runtime.settings = next;
            Ok(ok(settings::public(&runtime.settings)))
        }
        (&Method::GET, "/api/models" | "/api/health") => {
            let config = app.runtime.lock().expect("Desktop state").settings.clone();
            let provider = Provider::open(settings::endpoint(&config)).map_err(|error| {
                if path == "/api/models" {
                    ApiError::catalogue(error)
                } else {
                    ApiError::model(error, 10)
                }
            })?;
            let kind = if provider.kind() == Kind::Ollama {
                "ollama"
            } else {
                "openai"
            };
            let label = if provider.kind() == Kind::Ollama {
                "Ollama".to_owned()
            } else {
                app.text("prov.openaiName")
            };
            if path == "/api/models" {
                let mut published = app.compute.published_chat_models(&app).await;
                if let Some(model) = app.devices.get().and_then(devices::Devices::managed_model) {
                    published.push(json!({"name":model}));
                }
                let mut models = match provider.models().await {
                    Ok(models) => models,
                    Err(error) if published.is_empty() => return Err(ApiError::catalogue(error)),
                    Err(_) => Vec::new(),
                };
                models.append(&mut published);
                Ok(ok(json!({"provider":kind,"label":label,"models":models})))
            } else {
                let mut health = provider.health().await.unwrap_or_else(
                    |e| json!({"online":false,"error":ApiError::model(e,10).message(&app)}),
                );
                health["provider"] = json!(kind);
                health["label"] = json!(label);
                Ok(ok(health))
            }
        }
        (&Method::POST, "/api/chat") => {
            let parsing = profile.now();
            let request = body(req).await?;
            profile.finished("request_body_and_json", parsing);
            tokio::task::spawn_blocking(move || generation::start(app, request, profile))
                .await
                .map_err(|_| ApiError::internal())?
        }
        (&Method::POST, "/api/project/rewind") => agent::rewind(app, body(req).await?).await,
        (&Method::POST, "/api/hybrid") => hybrid::start(app, body(req).await?),
        (&Method::POST, "/api/cancel") => generation::cancel(&app, &body(req).await?),
        (&Method::POST, "/api/approve") => generation::approve(&app, &body(req).await?),
        (&Method::POST, "/api/shutdown") => {
            if app.runtime.lock().expect("Desktop state").active.is_some() {
                return Err(ApiError::bad("busy.stopFirst"));
            }
            let signal = app.shutdown.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                signal.cancel()
            });
            Ok(ok(json!({"ok":true})))
        }
        (&Method::GET, "/api/runtime/ownership") => Ok(ok(json!({
            "backend":"rust","pid":std::process::id(),"legacyDelegation":false,
            "http":"kvalah-desktop","chatStore":"kvalah-agent","provider":"kvalah-inference",
            "unsupportedRoutes":"reject",
            "mode":if app.compute.evaluation_preview() {"rust-native-preview"} else if app.compute.storage_product() {"rust-storage"} else {"rust-native-lab"}
        }))),
        _ if path == "/api/compute" || path.starts_with("/api/compute/") => {
            app.compute.handle(&app, req).await
        }
        (&Method::GET, "/i18n/locales.js") => Ok(full(
            StatusCode::OK,
            "text/javascript; charset=utf-8",
            app.i18n.script(),
        )),
        (&Method::GET, _) => static_asset(&app, &path).await,
        _ => Err(ApiError::new(StatusCode::NOT_FOUND, "srv.notFound")),
    }
}

async fn static_asset(app: &App, route: &str) -> ApiResult<Response<Body>> {
    let (file, kind) = match route {
        "/" => ("index.html", "text/html; charset=utf-8"),
        "/app.js"
        | "/devices.js"
        | "/compute.js"
        | "/compute-i18n.js"
        | "/compute-experience-i18n.js"
        | "/workspace.js"
        | "/i18n.js" => (&route[1..], "text/javascript; charset=utf-8"),
        "/style.css" | "/workspace.css" | "/compute-experience.css" => {
            (&route[1..], "text/css; charset=utf-8")
        }
        "/logo.svg" | "/app-icon.svg" => (&route[1..], "image/svg+xml"),
        "/favicon.ico" => ("favicon.ico", "image/x-icon"),
        "/icon-192.png" | "/icon-512.png" => (&route[1..], "image/png"),
        "/manifest.webmanifest" => ("manifest.webmanifest", "application/manifest+json"),
        _ => return Err(ApiError::new(StatusCode::NOT_FOUND, "srv.notFound")),
    };
    let data = tokio::fs::read(app.public.join(file))
        .await
        .map_err(|_| ApiError::new(StatusCode::NOT_FOUND, "srv.notFound"))?;
    Ok(full(StatusCode::OK, kind, data))
}

pub(crate) use compute::TransferIdentity;
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) use compute::physical::pair;
#[cfg(all(windows, debug_assertions))]
pub(crate) use compute::physical::stage as physical_stage;

pub async fn serve(profile: &Path, transfer: Option<TransferIdentity>) -> io::Result<()> {
    serve_mode(profile, transfer, false, false).await
}

pub async fn serve_local(profile: &Path) -> io::Result<()> {
    serve_mode(profile, None, true, false).await
}

pub(crate) async fn serve_registered(profile: &Path) -> io::Result<()> {
    let profile = compute::registered::profile_path(profile)?;
    serve_mode(&profile, None, true, true).await
}

pub(crate) fn plan_node_profile(profile: &Path) -> io::Result<()> {
    compute::node_profile::announce(profile)
}

pub(crate) async fn import_node_profile(
    profile: &Path,
    plan: kvalah_core::Sha256Digest,
) -> io::Result<()> {
    compute::node_profile::import(profile, plan).await
}

pub(crate) async fn rollback_node_profile(
    profile: &Path,
    plan: kvalah_core::Sha256Digest,
) -> io::Result<()> {
    compute::node_profile::rollback(profile, plan).await
}

pub(crate) fn plan_registered(profile: &Path, preview: bool) -> io::Result<()> {
    compute::registered::announce(profile, preview)
}

pub(crate) fn prepare_registered(
    profile: &Path,
    plan: kvalah_core::Sha256Digest,
    preview: bool,
    discard: bool,
) -> io::Result<()> {
    compute::registered::prepare(profile, plan, preview, discard)
}

async fn serve_mode(
    profile: &Path,
    transfer: Option<TransferIdentity>,
    local_workspace: bool,
    registered_workspace: bool,
) -> io::Result<()> {
    let parent = profile
        .parent()
        .ok_or_else(|| io::Error::other("missing profile directory"))?;
    let workspace_root = if registered_workspace || transfer.is_some() {
        profile
    } else {
        parent
    };
    let workspace = workspace_root.join("workspace");
    let workspace = workspace.canonicalize()?;
    if !workspace.is_dir() || workspace.parent() != Some(workspace_root) {
        return Err(io::Error::other("invalid laboratory workspace"));
    }
    let public = PathBuf::from(
        std::env::var_os("KVALAH_DESKTOP_PUBLIC")
            .ok_or_else(|| io::Error::other("missing public directory"))?,
    );
    if !public.is_absolute() {
        return Err(io::Error::other("absolute public path required"));
    }
    let i18n = i18n::Translations::load(&public)?;
    let data = Directory::open(profile).map_err(io::Error::other)?;
    let writer = data
        .lock_file(".kvalah-desktop-writer")
        .map_err(io::Error::other)?;
    writer
        .try_lock()
        .map_err(|_| io::Error::other("desktop profile has an active writer"))?;
    compute::node_profile::ensure_open(&data)?;
    let transfer = if registered_workspace {
        compute::registered::verify_directory(profile, &data)?;
        Some(compute::registered::open(&data)?)
    } else {
        transfer
    };
    let store = ChatStore::open_records(Directory::open(profile).map_err(io::Error::other)?)?;
    let parent_owned = local_workspace
        || transfer.is_some()
        || std::env::var_os("KVALAH_DESKTOP_PARENT_PIPE").is_some();
    let compute = compute::DesktopCompute::open(&data, transfer)?;
    let mut settings = settings::defaults(&workspace);
    if let Some(original) = data
        .read("settings.json", 4 << 20)
        .map_err(io::Error::other)?
    {
        let old: serde_json::Map<String, Value> = serde_json::from_slice(&original)?;
        settings
            .as_object_mut()
            .expect("settings object")
            .extend(old);
    }
    if !settings["modelResponseTimeoutMinutes"]
        .as_u64()
        .is_some_and(|m| (1..=u64::from(MAX_RESPONSE_MINUTES)).contains(&m))
    {
        settings["modelResponseTimeoutMinutes"] = json!(10);
    }
    // Absolute path comparisons for the laboratory profile use the OS canonical form.
    if settings["workspace"]
        .as_str()
        .is_none_or(|p| settings::compatible_workspace(&workspace, p).is_err())
    {
        settings["workspace"] = json!(settings::display_path(&workspace));
    }
    let version = fs::read(public.join("../package.json"))
        .ok()
        .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
        .and_then(|data| data["version"].as_str().map(str::to_owned))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
    let default_endpoint = settings::endpoint(&settings);
    // Load platform trust roots and prepare the configured HTTP client at startup.
    let configured_provider = Provider::open(default_endpoint.clone())
        .ok()
        .map(|provider| (default_endpoint, provider));
    let server = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = server.local_addr()?;
    let offload = offload::Offload::open(&workspace)?.map(Arc::new);
    let ipc = offload_service::Server::bind(offload.is_some())?;
    let offload_executor = ipc.as_ref().map(|server| server.executor.clone());
    let app = Arc::new(App {
        // Blocking tasks hold App until they finish. In particular EOF or
        // a slow publication cannot let another owner race their writes.
        _writer: writer,
        runtime: Mutex::new(Runtime {
            chats: Vec::new(),
            archives: Vec::new(),
            history: history::Progress::default(),
            dirty_chat: None,
            turns: std::collections::VecDeque::new(),
            settings,
            active: None,
            approvals: HashMap::new(),
            closing: false,
        }),
        store,
        configured_provider: Mutex::new(configured_provider),
        inventory: Arc::new(kvalah_agent::inventory::Inventory::new(
            profile.to_path_buf(),
        )),
        devices: OnceLock::new(),
        compute,
        offload,
        offload_executor,
        upload_jobs: Arc::new(tokio::sync::Semaphore::new(1)),
        history_slots: Arc::new(tokio::sync::Semaphore::new(history::HISTORY_SLOTS)),
        data,
        profile: profile.to_path_buf(),
        workspace,
        public,
        i18n,
        version,
        address,
        origin: format!("http://{address}"),
        token: hex(&random::<24>()?),
        epoch: hex(&random::<16>()?),
        local_workspace,
        registered_workspace,
        shutdown: CancellationToken::new(),
    });
    app.compute.restore_storage(&app).await;
    let catalogue = app.clone();
    let catalogue_task = tokio::task::spawn_blocking(move || {
        if let Err(error) = history::build(&catalogue) {
            catalogue
                .runtime
                .lock()
                .expect("Desktop state")
                .history
                .failed = true;
            eprintln!("Native history catalogue: {error}");
        }
    });
    // The catalogue can be scanned independently of the loopback listener.
    // Keep the task alive through shutdown so it cannot outlive the profile lock.
    app.devices
        .set(devices::Devices::open(&app)?)
        .map_err(|_| io::Error::other("repeated device initialization"))?;
    if let Some(devices) = app.devices.get() {
        devices.background(&app);
    }
    {
        let mut stdout = io::stdout().lock();
        let mut ready = json!({"type":"ready","origin":app.origin,"token":app.token,"pid":std::process::id(),"backend":"rust"});
        if let Some(server) = &ipc {
            let binding = &app
                .offload
                .as_ref()
                .expect("enabled Offload has a workspace")
                .binding;
            ready["offloadIpc"] = server.connection_details(binding);
        }
        writeln!(stdout, "{ready}")?;
        stdout.flush()?;
    }
    let ipc_task = ipc.map(|server| tokio::spawn(server.run(app.clone())));
    if parent_owned {
        // A closed parent pipe cancels the current turn before dropping the profile lock.
        let (closed, parent) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("desktop-parent-pipe".into())
            .spawn(move || {
                use std::io::Read;
                let _ = io::stdin().read(&mut [0u8; 1]);
                let _ = closed.send(());
            })?;
        let app = app.clone();
        tokio::spawn(async move {
            let _ = parent.await;
            generation::cancel_active(&app);
            for _ in 0..120 {
                if app.runtime.lock().expect("Desktop state").active.is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            app.shutdown.cancel();
        });
    }
    // One task per connection. Stop accepting while all slots are in use.
    // Reap completed entries first, including aborted or failed connections.
    const LIMIT_CONNECTIONS: usize = 64;
    let mut peak = 0usize;
    let mut accepted_count = 0u64;
    let mut draining = 0u64;
    let mut failed = 0u64;
    let mut jobs = tokio::task::JoinSet::new();
    let mut backoff = accept::Backoff::default();
    let accept_result = loop {
        tokio::select! {
            biased;
            ()=app.shutdown.cancelled()=>break Ok(()),
            Some(result)=jobs.join_next(),if !jobs.is_empty()=>{
                if !matches!(result,Ok(true)){failed+=1;}
            },
            accepted=backoff.accept(|| server.accept()),if jobs.len()<LIMIT_CONNECTIONS=>{
                let (tcp,_)=match accepted {
                    Ok(connection)=>connection,
                    Err(error)=>{
                        eprintln!("Desktop TCP accept failed: {error}");
                        break Err(error);
                    },
                };
                accepted_count+=1;
                peak=peak.max(jobs.len()+1);
                // Bound idle keep-alive occupancy during a burst. Established
                // sessions keep their normal lifetime and header deadline.
                let keep_alive=jobs.len()<LIMIT_CONNECTIONS*3/4;
                if !keep_alive {draining+=1;}
                let app=app.clone();
                jobs.spawn(async move {
                    let handler=hyper::service::service_fn(|request|dispatch(app.clone(),request));
                    hyper::server::conn::http1::Builder::new().keep_alive(keep_alive).timer(hyper_util::rt::TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(10))
                        .serve_connection(TokioIo::new(tcp),handler).await.is_ok()
                });
            }
        }
    };
    app.shutdown.cancel();
    if std::env::var("KVALAH_HTTP_TRACE").as_deref() == Ok("1") {
        eprintln!(
            "{}",
            serde_json::json!({"event":"http_connections","accepted":accepted_count,
            "peak":peak,"cap":LIMIT_CONNECTIONS,"draining":draining,"failed":failed,"remaining":jobs.len()})
        );
    }
    jobs.shutdown().await;
    if let Some(task) = ipc_task {
        task.await.map_err(io::Error::other)??;
    }
    let _ = catalogue_task.await;
    let recoverable = {
        let mut runtime = app.runtime.lock().expect("Desktop state");
        let result = history::settle_dirty(&app, &mut runtime);
        if let Err(error) = result {
            eprintln!("Unpublished Native chat at shutdown: {error:?}");
            if let Some(record) = runtime.dirty_chat.as_mut() {
                history::stash(&app, record);
            }
        }
        let recoverable = runtime.active.is_none()
            && runtime
                .dirty_chat
                .as_ref()
                .is_none_or(|record| record.journaled);
        if app.local_workspace {
            eprintln!(
                "{}",
                json!({"event":"workspace_exit","result":if !recoverable {
                "unconfirmed"
            } else if runtime.dirty_chat.is_some() {
                "pending_recovery_journal"
            } else {"settled"}})
            );
        }
        recoverable
    };
    if let Some(devices) = app.devices.get() {
        devices.shutdown(&app).await?;
    }
    app.compute.shutdown().await?;
    accept_result?;
    if !recoverable {
        Err(io::Error::other(
            "Native workspace closed without a durable terminal checkpoint",
        ))
    } else {
        Ok(())
    }
}
