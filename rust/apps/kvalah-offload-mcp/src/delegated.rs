use crate::ipc_client::LocalClient;
use kvalah_offload::{
    Control, Error, Request, Workspace,
    delegation::{Failure, Result, Task},
    ipc::Method,
};
use reqwest::{
    Client,
    header::{HeaderValue, ORIGIN},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

const RESPONSE_BYTES: usize = 256 * 1024;
const MAX_TASKS: usize = 4;

pub(crate) fn elapsed(stage: &'static str, start: std::time::Instant) {
    if env::var("KVALAH_OFFLOAD_STAGE_TIMES").as_deref() == Ok("1") {
        eprintln!(
            "bridge_ns {}",
            json!({"stage":stage,"ns":start.elapsed().as_nanos()})
        );
    }
}

pub(crate) struct Bridge {
    transport: Transport,
    runtime: tokio::runtime::Runtime,
    pub(crate) timeout: Duration,
}

enum Transport {
    Http(Http),
    Ipc(LocalClient),
}

struct Http {
    url: String,
    origin: String,
    token: HeaderValue,
    http: Client,
}

impl Bridge {
    pub(crate) fn load() -> kvalah_offload::Result<Option<Self>> {
        if env::var("KVALAH_NATIVE_OFFLOAD").ok().as_deref() != Some("1") {
            return Ok(None);
        }
        let timeout = Duration::from_millis(match env::var("KVALAH_OFFLOAD_REQUEST_TIMEOUT_MS") {
            Ok(value) => value
                .parse::<u64>()
                .ok()
                .filter(|ms| (100..=600_000).contains(ms))
                .ok_or(Error::InvalidArguments)?,
            Err(env::VarError::NotPresent) => 180_000,
            Err(_) => return Err(Error::InvalidArguments),
        });
        let transport = if env::var("KVALAH_NATIVE_OFFLOAD_IPC").ok().as_deref() == Some("1") {
            Transport::Ipc(LocalClient::load()?)
        } else {
            Transport::Http(Http::load()?)
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_io()
            .enable_time()
            .build()
            .map_err(|_| Error::InvalidArguments)?;
        Ok(Some(Self {
            transport,
            runtime,
            timeout,
        }))
    }

    pub(crate) fn is_shared(&self) -> bool {
        matches!(self.transport, Transport::Ipc(_))
    }

    fn request(&self, workspace: &Workspace, task: Value, control: &Control) -> Result<Value> {
        control.check()?;
        let validated = Task::parse(task.clone())?;
        workspace.check_delegation_input(&validated)?;
        self.call(workspace, Method::Delegate, task, control)
    }

    pub(crate) fn call(
        &self,
        workspace: &Workspace,
        method: Method,
        args: Value,
        control: &Control,
    ) -> Result<Value> {
        let timeout = control.remaining().as_millis().min(600_000) as u64;
        if timeout < 100 {
            return Err(Error::Deadline.into());
        }
        self.runtime.block_on(async {
            let interrupted = async {
                loop {
                    if let Err(error) = control.check() {
                        break Err(error.into());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let exchange = async {
                match &self.transport {
                    Transport::Ipc(ipc) => ipc.call(workspace, method, args, timeout).await,
                    Transport::Http(http) if method == Method::Delegate => http.exchange(
                        json!({"workspace":workspace.delegation_scope(),"task":args,"timeoutMs":timeout})
                    ).await,
                    Transport::Http(_) => Err(Failure::ModelUnavailable),
                }
            };
            tokio::select! {
                biased;
                stopped = interrupted => stopped,
                result = exchange => result,
            }
        })
    }
}

impl Http {
    fn load() -> kvalah_offload::Result<Self> {
        let origin = env::var("KVALAH_OFFLOAD_ENDPOINT").map_err(|_| Error::InvalidArguments)?;
        let address: SocketAddrV4 = origin
            .strip_prefix("http://")
            .and_then(|value| value.parse().ok())
            .filter(|address: &SocketAddrV4| {
                *address.ip() == Ipv4Addr::LOCALHOST && address.port() != 0
            })
            .ok_or(Error::InvalidArguments)?;
        let mut token = HeaderValue::from_str(
            &env::var("KVALAH_OFFLOAD_TOKEN").map_err(|_| Error::InvalidArguments)?,
        )
        .map_err(|_| Error::InvalidArguments)?;
        if token.as_bytes().len() != 48 || !token.as_bytes().iter().all(u8::is_ascii_hexdigit) {
            return Err(Error::InvalidArguments);
        }
        token.set_sensitive(true);
        let origin = format!("http://{address}");
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|_| Error::InvalidArguments)?;
        Ok(Self {
            url: format!("{origin}/api/offload/v1/delegate"),
            origin,
            token,
            http,
        })
    }

    async fn exchange(&self, input: Value) -> Result<Value> {
        let sending = std::time::Instant::now();
        let mut response = self
            .http
            .post(&self.url)
            .header(ORIGIN, &self.origin)
            .header("x-local-token", self.token.clone())
            .json(&input)
            .send()
            .await
            .map_err(|_| Failure::ModelUnavailable)?;
        elapsed("http_headers", sending);
        let headers = std::time::Instant::now();
        if response.status().is_client_error() || response.status().is_server_error() {
            let status = response.status().as_u16();
            return match status {
                403 => Err(Failure::Workspace(Error::DeniedPath)),
                429 => Err(Failure::ResourceBusy),
                _ => Err(Failure::ModelUnavailable),
            };
        }
        if !response.status().is_success()
            || !response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("application/x-ndjson"))
        {
            return Err(Failure::ModelInterrupted);
        }
        let mut body = Vec::new();
        while let Some(bytes) = response
            .chunk()
            .await
            .map_err(|_| Failure::ModelInterrupted)?
        {
            if body.len().saturating_add(bytes.len()) > RESPONSE_BYTES {
                return Err(Failure::ModelResponse);
            }
            body.extend_from_slice(&bytes);
        }
        elapsed("http_body", headers);
        let terminal: Value =
            serde_json::from_slice(&body).map_err(|_| Failure::ModelInterrupted)?;
        if terminal["type"] == "error" {
            return Err(wire_failure(terminal["code"].as_str().unwrap_or_default()));
        }
        if terminal["type"] != "result" || !terminal["result"].is_object() {
            return Err(Failure::ModelInterrupted);
        }
        Ok(terminal["result"].clone())
    }
}

pub(crate) fn wire_failure(code: &str) -> Failure {
    match code {
        "INVALID_DELEGATION_TASK" => Failure::InvalidTask,
        "CONTEXT_OVERFLOW" => Failure::ContextOverflow,
        "TOKENIZER_ERROR" => Failure::Tokenizer,
        "INVALID_MODEL_RESPONSE" => Failure::ModelResponse,
        "MODEL_OUTPUT_LIMIT" => Failure::ModelOutputLimit,
        "LOCAL_MODEL_TIMEOUT" => Failure::ModelTimeout,
        "LOCAL_MODEL_INTERRUPTED" => Failure::ModelInterrupted,
        "RESOURCE_BUSY" => Failure::ResourceBusy,
        "RESOURCE_DENIED" => Failure::ResourceDenied,
        "RESOURCE_QUIESCENCE_UNCONFIRMED" => Failure::QuiescenceUnconfirmed,
        "CANCELLED" => Error::Cancelled.into(),
        "DEADLINE_EXCEEDED" => Error::Deadline.into(),
        "PATH_DENIED" => Error::DeniedPath.into(),
        "INVALID_ARGUMENTS" => Error::InvalidArguments.into(),
        "INVALID_PATTERN" => Error::InvalidPattern.into(),
        "PARSE_FAILED" => Error::ParseFailed.into(),
        "INVALID_WORKSPACE" => Error::InvalidWorkspace.into(),
        "INVALID_SECRET_POLICY" => Error::InvalidSecretPolicy.into(),
        "INVALID_PATH" => Error::InvalidPath.into(),
        "LINK_DENIED" => Error::Link.into(),
        "NOT_FOUND" => Error::NotFound.into(),
        "NOT_REGULAR" => Error::NotRegular.into(),
        "FILE_TOO_LARGE" => Error::TooLarge.into(),
        "FILE_CHANGED" => Error::Changed.into(),
        "NON_TEXT_FILE" => Error::Binary.into(),
        "READ_FAILED" => Error::ReadFailed.into(),
        "READ_BUDGET_EXCEEDED" => Error::Budget.into(),
        "SENSITIVE_CONTENT" => Error::Sensitive.into(),
        _ => Failure::ModelUnavailable,
    }
}

pub(crate) enum RequestKind {
    Delegate,
    Batch,
    Auto,
}

impl RequestKind {
    pub(crate) fn from_name(value: &str) -> Option<Self> {
        match value {
            "kvalah_delegate" => Some(Self::Delegate),
            "kvalah_batch" => Some(Self::Batch),
            "kvalah_auto" => Some(Self::Auto),
            _ => None,
        }
    }

    pub(crate) fn run(
        self,
        bridge: &Bridge,
        work: &Workspace,
        args: Value,
        control: &Control,
    ) -> Result<Value> {
        match self {
            Self::Delegate => bridge.request(work, args, control),
            Self::Batch => {
                let Some(fields) = args.as_object().filter(|fields| fields.len() == 1) else {
                    return Err(Failure::InvalidTask);
                };
                let tasks = fields
                    .get("tasks")
                    .and_then(Value::as_array)
                    .filter(|tasks| (1..=MAX_TASKS).contains(&tasks.len()))
                    .ok_or(Failure::InvalidTask)?;
                let mut results = Vec::with_capacity(tasks.len());
                for item in tasks {
                    control.check()?;
                    results.push(match bridge.request(work, item.clone(), control) {
                        Ok(result) => json!({"ok":true,"result":result}),
                        Err(error) => {
                            json!({"ok":false,"error":error.message(),"code":error.code()})
                        }
                    });
                }
                Ok(json!({"results":results}))
            }
            Self::Auto => auto(bridge, work, args, control),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Auto {
    goal: String,
    grounding: Option<String>,
    context: Option<String>,
    paths: Option<Vec<String>>,
    query: Option<String>,
    kind: Option<String>,
    prefer: Option<String>,
    #[serde(default)]
    context_already_loaded: bool,
    #[serde(default)]
    already_read: Vec<String>,
}

fn declined(reason: &'static str) -> Value {
    let advice = "Handle this task using the primary agent and verified workspace information.";
    json!({"level":3,"code":"LOCAL_DELEGATION_UNVERIFIED","requiresVerification":true,
        "route":{"level":3,"outcome":"handoff","reason":reason,"advice":advice,
            "returnToPrimary":true,"cloudTelemetry":"NOT_MEASURED"},"advice":advice})
}

fn auto(bridge: &Bridge, work: &Workspace, input: Value, control: &Control) -> Result<Value> {
    if input
        .as_object()
        .is_none_or(|fields| fields.values().any(Value::is_null))
    {
        return Err(Failure::InvalidTask);
    }
    let args: Auto = serde_json::from_value(input).map_err(|_| Failure::InvalidTask)?;
    if args
        .grounding
        .as_deref()
        .is_some_and(|s| !matches!(s, "draft" | "extract" | "evidence" | "safe"))
        || args.goal.trim().is_empty()
        || args.goal.encode_utf16().count() > 4000
        || args
            .context
            .as_ref()
            .is_some_and(|s| s.encode_utf16().count() > 24_000)
        || args
            .query
            .as_ref()
            .is_some_and(|s| s.encode_utf16().count() > 500)
        || args
            .paths
            .as_ref()
            .is_some_and(|paths| !(1..=32).contains(&paths.len()))
        || args.already_read.len() > 32
        || args.already_read.iter().any(|p| p.len() > 4096)
        || args
            .prefer
            .as_deref()
            .is_some_and(|mode| !matches!(mode, "auto" | "local"))
        || args.kind.as_deref().is_some_and(|kind| {
            !matches!(
                kind,
                "summarize" | "logs" | "review" | "tests" | "documentation" | "transform"
            )
        })
    {
        return Err(Failure::InvalidTask);
    }

    let goal = args.goal.trim().to_lowercase();
    if [
        "security",
        "vulnerab",
        "exploit",
        "authentication",
        "approve",
        "safe to merge",
        "publish",
        "release",
        "безопасн",
        "уязвим",
        "одобри",
        "можно ли",
        "релиз",
    ]
    .iter()
    .any(|phrase| goal.contains(phrase))
    {
        return Ok(declined(
            "Security and authorization decisions require the primary agent.",
        ));
    }
    let prefer_local = args.prefer.as_deref() == Some("local");
    if !prefer_local && args.context_already_loaded {
        return Ok(declined(
            "The source is already in the primary agent context.",
        ));
    }
    if let Some(operation) = deterministic(args.goal.trim(), args.paths.as_deref()) {
        let op = operation["op"].clone();
        let mut answer = if bridge.is_shared() {
            bridge.call(work, Method::Compute, operation, control)?
        } else {
            work.execute(Request::parse(operation)?, control)?
        };
        answer["route"] = json!({"level":1,"op":op,"outcome":"deterministic","modelCalls":0,"reason":"A deterministic operation answers this request."});
        return Ok(answer);
    }
    if args.paths.is_none() && args.context.as_ref().is_none_or(|s| s.trim().is_empty()) {
        return Ok(declined("No eligible source provided."));
    }
    let kind = args.kind.as_deref().unwrap_or_else(|| {
        if goal.contains("logs") || goal.contains("лог") {
            "logs"
        } else if goal.contains("review") || goal.contains("ревью") {
            "review"
        } else {
            "summarize"
        }
    });
    let mut task = json!({"kind":kind,"instruction":args.goal});
    for (field, value) in [
        ("paths", json!(args.paths)),
        ("context", json!(args.context)),
        ("query", json!(args.query)),
        ("grounding", json!(args.grounding)),
    ] {
        if !value.is_null() {
            task[field] = value;
        }
    }
    let (bytes, files, lookup, preview, read) =
        work.routing_inputs(Task::parse(task.clone())?, &args.already_read, control)?;
    let annotate = |mut result: Value| {
        result["route"]["unreadBytes"] = json!(bytes);
        result["route"]["unreadFiles"] = json!(files);
        result["route"]["previewFileBytesRead"] = json!(read);
        result
    };
    if !prefer_local && bytes == 0 {
        return Ok(annotate(declined(
            "All supplied sources have already been read.",
        )));
    }
    let explicit = args.grounding.as_deref();
    let extract =
        explicit == Some("extract") || (lookup && matches!(explicit, None | Some("safe")));
    if extract {
        task["grounding"] = json!("extract");
    } else if !prefer_local && bytes < 6000 {
        return Ok(annotate(declined(
            "Less than 6000 unread UTF-8 bytes for local generation.",
        )));
    }
    if !extract && explicit.is_none() && files > 0 && !prefer_local {
        task["strategy"] = json!("auto-files");
    }
    // Submit even CPU-only record work through the authenticated Desktop. No
    // preflight data is returned as a substitute for its workspace grant.
    let answer = match bridge.request(work, task, control) {
        Ok(mut result) => {
            if result["verificationContract"] == "kvalah/evidence/2"
                && result["code"] != "RESULT_TOO_LARGE"
                && result["snapshotDigest"] != preview
            {
                return Ok(annotate(declined(
                    "Source changed during routing. Review the current snapshot.",
                )));
            }
            let assessment = result["checks"]["outputAssessment"]
                .as_str()
                .unwrap_or_default();
            let outcome = match (result["level"].as_u64(), assessment) {
                (Some(3), _) => "handoff",
                (_, "literal-only") => "literal-quote",
                (_, "bounded-field-search" | "extractive-record") => "record-contract",
                _ => "unverified-draft",
            };
            if !result["route"].is_object() {
                result["route"] = json!({"level":result["level"],"kind":kind,"reason": if prefer_local {
                    "Explicit local preference."
                }else{"Unread input meets the local generation budget."}});
            }
            if outcome == "unverified-draft" || outcome == "literal-quote" {
                if result["coverage"]["complete"] == false {
                    result["route"]["partial"] = json!(true);
                    result["route"]["reason"] =
                        json!("Partial source coverage. Verify against the omitted ranges.");
                }
                result["code"] = json!("LOCAL_DELEGATION_UNVERIFIED");
                result["requiresVerification"] = json!(true);
                result["route"]["returnToPrimary"] = json!(true);
            }
            result["route"]["outcome"] = json!(outcome);
            result["route"]["execution"] = json!(if extract {
                "deterministic"
            } else {
                "local-model"
            });
            result["route"]["cloudTelemetry"] = json!("NOT_MEASURED");
            result
        }
        Err(Failure::ModelUnavailable) => declined("Local service or model unavailable."),
        Err(Failure::ResourceBusy) => declined("Local queue busy."),
        Err(Failure::ContextOverflow) => declined("Local context budget exceeded."),
        Err(error) => return Err(error),
    };
    Ok(annotate(answer))
}

fn deterministic(goal: &str, paths: Option<&[String]>) -> Option<Value> {
    // Workspace-wide queries are only routed when the caller supplied no
    // narrower paths. Keep the case of the requested symbol or literal.
    if paths.is_none()
        && let Some((verb, name)) = goal.split_once(' ')
    {
        let term = name.trim();
        if !term.is_empty() && term.len() <= 128 {
            match verb.to_ascii_lowercase().as_str() {
                "search" => return Some(json!({"op":"search","pattern":term})),
                "references" | "symbols"
                    if term
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.')) =>
                {
                    return Some(json!({"op":verb.to_ascii_lowercase(),"name":term}));
                }
                _ => {}
            }
        }
    }
    let mut call = match goal.to_lowercase().as_str() {
        "sha-256" | "sha256" | "hash" | "контрольная сумма" => json!({"op":"hash"}),
        "calculate sha-256" => json!({"op":"hash"}),
        "todos" | "todo" | "list todos" | "найди todo" => json!({"op":"todo"}),
        "dependency graph" | "import graph" | "граф зависимостей" => {
            json!({"op":"deps"})
        }
        "outline" | "outline file" | "структура файла" if paths.is_some_and(|p| p.len() == 1) =>
        {
            json!({"op":"outline","path":paths?[0]})
        }
        "workspace stats" | "count files" | "статистика workspace" => {
            json!({"op":"stats"})
        }
        _ => return None,
    };
    if call["op"] == "hash"
        && let Some(paths) = paths
    {
        call["paths"] = json!(paths);
    }
    if paths.is_some() && !matches!(call["op"].as_str(), Some("hash" | "outline")) {
        return None;
    }
    Some(call)
}

pub(crate) fn tools() -> [Value; 3] {
    let properties = json!({
        "kind":{"type":"string","enum":["summarize","logs","documentation","tests","review","transform"]},
        "instruction":{"type":"string","minLength":1,"maxLength":4000},
        "context":{"type":"string","maxLength":24000},
        "paths":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"string"}},
        "tailBytes":{"type":"integer","minimum":1},
        "query":{"type":"string","maxLength":500},
        "strategy":{"type":"string","enum":["auto","direct","map-reduce","retrieve"]},
        "grounding":{"type":"string","enum":["draft","extract","evidence","safe"],
          "description":"For record lookups use extract for deterministic scanning, evidence for a local model choice, safe for checked selection with explicit handoff. Default draft."},
    });
    let task = json!({"type":"object","additionalProperties":false,"required":["kind","instruction"],
        "properties":properties});
    let annotations = json!({"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false,"idempotentHint":false});
    [
        json!({"name":"kvalah_delegate","description":"Read-only draft from the configured local model. Verify quotes and coverage.",
          "annotations":annotations,"inputSchema":task}),
        json!({"name":"kvalah_batch","description":"Run up to four independent local draft requests with isolated failures.",
          "annotations":annotations,"inputSchema":{"type":"object","required":["tasks"],"additionalProperties":false,
          "properties":{"tasks":{"type":"array","minItems":1,"maxItems":4,"items":task}}}}),
        json!({"name":"kvalah_auto","description":"Choose a deterministic operation, a local draft, or return control to the primary agent.",
          "annotations":annotations,"inputSchema":{"type":"object","additionalProperties":false,"required":["goal"],
          "properties":{"grounding":properties["grounding"],"goal":{"type":"string","minLength":1,"maxLength":4000},"paths":properties["paths"],
          "context":properties["context"],"query":properties["query"],"kind":properties["kind"],
          "prefer":{"type":"string","enum":["auto","local"]},"contextAlreadyLoaded":{"type":"boolean"},
          "alreadyRead":{"type":"array","maxItems":32,"items":{"type":"string","maxLength":4096}}}}}),
    ]
}
