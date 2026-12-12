use crate::{DEFAULT_RESPONSE_MINUTES, Failure, Invocation};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    time::Instant,
};
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;
use url::Url;

pub(crate) mod dispatch;
mod local_model;
use dispatch::{Attempt, Upstream};
pub use dispatch::{DispatchEvidence, DispatchIntent};
pub use local_model::LocalModelLimits;

#[cfg(test)]
#[path = "provider_deadline_tests.rs"]
mod deadline_tests;

const FRAME_LIMIT: usize = 2 << 20;
const TOOL_FRAME_BYTES: usize = 4 << 20;
const ERROR_BODY_LIMIT: usize = 64 << 10;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Ollama,
    Openai,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Endpoint {
    pub kind: Kind,
    pub base: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub peer_token: String,
    #[serde(default)]
    pub local_only: bool,
}

#[derive(Clone)]
pub struct Provider {
    kind: Kind,
    base: String,
    client: reqwest::Client,
    headers: HeaderMap,
    peer: bool,
    local_only: bool,
    local_address: Option<SocketAddrV4>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalExecution {
    address: SocketAddrV4,
    kind: Kind,
    pid: u32,
    created: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dispatch {
    #[default]
    Unsent,
    Unconfirmed,
    Terminal,
}

pub type ObserveExecution<'a> = &'a mut (dyn FnMut(DispatchEvidence) -> Result<(), Failure> + Send);

impl Provider {
    pub fn open(config: Endpoint) -> Result<Self, Failure> {
        Self::open_with(config, false)
    }

    pub(crate) fn open_peer_upstream(config: Endpoint) -> Result<Self, Failure> {
        Self::open_with(config, true)
    }

    fn open_with(config: Endpoint, peer_upstream: bool) -> Result<Self, Failure> {
        let base = config.base.trim_end_matches('/');
        let base = if config.kind == Kind::Openai {
            base.trim_end_matches("/chat/completions")
        } else {
            base
        };
        let url = Url::parse(base).map_err(|_| Failure::InvalidSettings)?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(Failure::InvalidSettings);
        }
        let mut headers = HeaderMap::new();
        let peer = !config.peer_token.is_empty();
        let local_address = if cfg!(any(windows, target_os = "macos")) && !peer {
            local_address(&url, config.kind)
        } else {
            None
        };
        if peer && !config.api_key.is_empty() {
            return Err(Failure::InvalidSettings);
        }
        for (key, value) in [
            (
                AUTHORIZATION,
                (!config.api_key.is_empty()).then(|| format!("Bearer {}", config.api_key)),
            ),
            (
                reqwest::header::HeaderName::from_static("x-kvalah-token"),
                peer.then_some(config.peer_token),
            ),
        ] {
            if let Some(value) = value {
                let mut header =
                    HeaderValue::from_str(&value).map_err(|_| Failure::InvalidSettings)?;
                header.set_sensitive(true);
                headers.insert(key, header);
            }
        }
        let mut builder = reqwest::Client::builder().default_headers(headers.clone());
        if peer || config.local_only || local_address.is_some() || peer_upstream {
            builder = builder
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none());
        }
        if peer_upstream {
            builder = builder.resolve("localhost", std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
        }
        if config.local_only {
            if url.scheme() != "http" || url.query().is_some() || peer {
                return Err(Failure::InvalidSettings);
            }
            match url.host() {
                Some(url::Host::Ipv4(ip)) if ip.is_loopback() => {}
                Some(url::Host::Ipv6(ip)) if ip.is_loopback() => {}
                Some(url::Host::Domain("localhost")) => {
                    builder = builder
                        .resolve("localhost", std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
                }
                _ => return Err(Failure::InvalidSettings),
            }
        }
        if local_address.is_some() {
            // Tracked requests and probes cannot reuse a socket that was
            // established before the listener identity check.
            builder = builder.pool_max_idle_per_host(0);
        }
        let client = builder.build().map_err(|_| Failure::ModelConnectionLost)?;
        Ok(Self {
            kind: config.kind,
            base: base.to_owned(),
            client,
            headers,
            peer,
            local_only: config.local_only,
            local_address,
        })
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    async fn probe(&self, suffix: &str, payload: Option<Value>) -> Result<Value, Failure> {
        self.probe_at(&self.base, suffix, payload, None).await
    }

    async fn probe_at(
        &self,
        base: &str,
        suffix: &str,
        payload: Option<Value>,
        execution: Option<LocalExecution>,
    ) -> Result<Value, Failure> {
        let url = format!("{base}{suffix}");
        let request = match payload {
            Some(payload) => self.client.post(url).json(&payload),
            None => self.client.get(url),
        };
        let request = request.build().map_err(|_| Failure::InvalidSettings)?;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut response = if let Some(execution) = execution {
                dispatch::bound(request, &self.headers, execution, || Ok(())).await?
            } else {
                self.execute(request).await?
            };
            if !response.status().is_success() {
                return Err(Failure::ModelProviderError);
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                if body.len().saturating_add(chunk.len()) > 8 << 20 {
                    return Err(Failure::ModelProviderError);
                }
                body.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&body).map_err(|_| Failure::ModelProviderError)
        })
        .await
        .map_err(|_| Failure::ModelTimeout)?
    }

    pub async fn models(&self) -> Result<Vec<Value>, Failure> {
        let data = self
            .probe(
                if self.kind == Kind::Ollama {
                    "/api/tags"
                } else {
                    "/models"
                },
                None,
            )
            .await?;
        let entries = data
            .get("data")
            .or_else(|| data.get("models"))
            .and_then(Value::as_array)
            .ok_or(Failure::ModelProviderError)?;
        Ok(entries
            .iter()
            .filter_map(|entry| {
                let name = entry.get("id").or_else(|| entry.get("name"))?.as_str()?;
                let mut item = json!({"name":name});
                if let Some(size) = entry.get("size") {
                    item["size"] = size.clone();
                }
                Some(item)
            })
            .collect())
    }

    pub async fn capabilities(&self, model: &str) -> Result<Vec<String>, Failure> {
        if self.kind == Kind::Openai {
            // The wire protocol does not attest this model or its template.
            // Auto Agent may use its own text tool format on a text model.
            return Ok(Vec::new());
        }
        let data = self
            .probe("/api/show", Some(json!({"model":model})))
            .await?;
        Ok(data["capabilities"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect())
    }

    pub async fn health(&self) -> Result<Value, Failure> {
        if self.kind == Kind::Openai {
            return self
                .models()
                .await
                .map(|models| json!({"online":true,"running":[],"models":models.len()}));
        }
        let data = self.probe("/api/ps", None).await?;
        let running: Vec<_> = ollama_models(&data)?
            .iter()
            .map(|m| {
                let mut view = json!({});
                for (wire, field) in [
                    ("name", "name"),
                    ("size", "size"),
                    ("size_vram", "vram"),
                    ("context_length", "context"),
                ] {
                    if let Some(value) = m.get(wire) {
                        view[field] = value.clone()
                    }
                }
                view
            })
            .collect();
        Ok(json!({"online":true,"running":running}))
    }

    fn local_execution(&self) -> Option<LocalExecution> {
        let address = self.local_address?;
        let process = kvalah_platform::local_listener(address).ok()??;
        let name = process.executable.to_ascii_lowercase();
        let expected = match self.kind {
            Kind::Openai => ["llama-server", "llama-server.exe"],
            Kind::Ollama => ["ollama", "ollama.exe"],
        };
        expected.contains(&name.as_str()).then_some(LocalExecution {
            address,
            kind: self.kind,
            pid: process.pid,
            created: process.created,
        })
    }

    /// Evidence here covers execution. Resident weights still consume memory
    /// and continue to be accounted for by resource admission.
    pub async fn execution_idle(&self, previous: LocalExecution, observed: bool) -> bool {
        if kvalah_platform::process_has_exited(previous.pid).is_ok_and(|exited| exited) {
            return true;
        }
        if !observed || self.local_execution() != Some(previous) {
            return false;
        }
        let idle = async {
            let execution = Some(previous);
            if self.kind == Kind::Ollama {
                let data = self
                    .probe_at(&self.base, "/api/ps", None, execution)
                    .await?;
                // Ollama only describes residency. An empty validated list
                // after observed execution also excludes a running model.
                return Ok(ollama_models(&data)?.is_empty());
            }
            let root = self.base.strip_suffix("/v1").unwrap_or(&self.base);
            let properties = self.probe_at(root, "/props", None, execution).await?;
            let slots = self.probe_at(root, "/slots", None, execution).await?;
            Ok(llama_slots_idle(&properties, &slots))
        }
        .await;
        matches!(idle, Ok::<bool, Failure>(true)) && self.local_execution() == Some(previous)
    }

    pub async fn generate(
        &self,
        input: &Value,
        cancel: CancellationToken,
        output: Sender<Value>,
    ) -> Result<(), Failure> {
        self.generate_tracked(input, cancel, output, &mut Dispatch::Unsent, None)
            .await
    }

    pub async fn generate_tracked(
        &self,
        input: &Value,
        cancel: CancellationToken,
        output: Sender<Value>,
        dispatch: &mut Dispatch,
        observe: Option<ObserveExecution<'_>>,
    ) -> Result<(), Failure> {
        let minutes = match input.get("responseTimeoutMinutes") {
            None => DEFAULT_RESPONSE_MINUTES,
            Some(v) => v
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or(Failure::InvalidSettings)?,
        };
        let deadline = Invocation::new(minutes, cancel)?;
        self.generate_in(input, deadline, output, dispatch, observe)
            .await
    }

    async fn generate_in(
        &self,
        input: &Value,
        deadline: Invocation,
        output: Sender<Value>,
        dispatch: &mut Dispatch,
        observe: Option<ObserveExecution<'_>>,
    ) -> Result<(), Failure> {
        let mut attempt = Attempt::default();
        let result = self
            .stream(input, deadline, output, &mut attempt, observe)
            .await;
        *dispatch = attempt.status;
        result
    }

    async fn stream(
        &self,
        input: &Value,
        deadline: Invocation,
        output: Sender<Value>,
        attempt: &mut Attempt,
        mut observe: Option<ObserveExecution<'_>>,
    ) -> Result<(), Failure> {
        let mut payload = payload(self.kind, input)?;
        let suffix = if self.kind == Kind::Ollama {
            "/api/chat"
        } else {
            "/chat/completions"
        };
        let url = format!("{}{suffix}", self.base);
        let start = Instant::now();
        let mut retried = false;
        let mut response = loop {
            let mut req = self
                .client
                .post(&url)
                .json(&payload)
                .timeout(deadline.remaining());
            if self.peer {
                req = req.header(
                    "x-kvalah-model-budget-ms",
                    deadline.remaining().as_millis().max(1).to_string(),
                );
            }
            let request = req.build().map_err(|_| Failure::InvalidModelRequest)?;
            let mut response = deadline
                .wait(self.send_http(request, attempt, &mut observe))
                .await??;
            if response.status().is_success() {
                break response;
            }
            if response.status().as_u16() != 400 || self.kind != Kind::Openai {
                return Err(Failure::ModelProviderError);
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = deadline.wait(response.chunk()).await?? {
                if bytes.len() + chunk.len() > ERROR_BODY_LIMIT {
                    return Err(Failure::ModelProviderError);
                }
                bytes.extend_from_slice(&chunk);
            }
            if !unsupported_parameter(&bytes) {
                return Err(Failure::ModelProviderError);
            }
            attempt.terminal(&mut observe)?;
            if retried {
                return Err(Failure::ModelProviderError);
            }
            let obj = payload
                .as_object_mut()
                .ok_or(Failure::InvalidModelRequest)?;
            obj.remove("stream_options");
            obj.remove("response_format");
            retried = true;
        };
        let mut state = StreamState::new(self.kind, start);
        let mut line = Vec::new();
        loop {
            let next = deadline.wait(response.chunk()).await??;
            let Some(chunk) = next else { break };
            for part in chunk.split_inclusive(|&c| c == b'\n') {
                if line.len().saturating_add(part.len()) > FRAME_LIMIT {
                    return Err(Failure::ModelStreamInterrupted);
                }
                line.extend_from_slice(part);
                if line.ends_with(b"\n") {
                    let events = state.parse(&line)?;
                    if state.terminal {
                        attempt.terminal(&mut observe)?;
                    } else if state.executing {
                        attempt.observed(&mut observe)?;
                    }
                    for event in events {
                        send(&output, &deadline, event).await?;
                    }
                    line.clear();
                    if state.terminal {
                        break;
                    }
                }
            }
            if state.terminal {
                break;
            }
        }
        if !line.is_empty() {
            let events = state.parse(&line)?;
            if state.terminal {
                attempt.terminal(&mut observe)?;
            } else if state.executing {
                attempt.observed(&mut observe)?;
            }
            for event in events {
                send(&output, &deadline, event).await?;
            }
        }
        let events = state.finish()?;
        attempt.terminal(&mut observe)?;
        for event in events {
            send(&output, &deadline, event).await?;
        }
        Ok(())
    }

    pub(crate) async fn send_http(
        &self,
        request: reqwest::Request,
        attempt: &mut Attempt,
        observe: &mut Option<ObserveExecution<'_>>,
    ) -> Result<Upstream, Failure> {
        let response = if let Some(instance) = observe.as_ref().and_then(|_| self.local_execution())
        {
            dispatch::bound(request, &self.headers, instance, || {
                attempt.begin(Some(instance), observe)
            })
            .await
        } else {
            attempt.begin(None, observe)?;
            self.execute(request).await
        }?;
        attempt.headers(&response, observe)?;
        Ok(response)
    }

    async fn execute(&self, request: reqwest::Request) -> Result<Upstream, Failure> {
        self.client
            .execute(request)
            .await
            .map(Upstream::Generic)
            .map_err(|error| {
                if error.is_timeout() {
                    Failure::ModelTimeout
                } else {
                    Failure::ModelConnectionLost
                }
            })
    }
}

fn unsupported_parameter(body: &[u8]) -> bool {
    if matches!(
        body.trim_ascii(),
        b"unsupported stream_options" | b"response_format unsupported"
    ) {
        return true;
    }
    serde_json::from_slice::<Value>(body).is_ok_and(|data| {
        let error = &data["error"];
        error["type"] == "invalid_request_error"
            && error["code"] == "unsupported_parameter"
            && matches!(
                error["param"].as_str(),
                Some("stream_options" | "response_format" | "json_schema")
            )
    })
}
fn local_address(url: &Url, kind: Kind) -> Option<SocketAddrV4> {
    if url.scheme() != "http" || url.query().is_some() {
        return None;
    }
    match (kind, url.path()) {
        (Kind::Ollama, "/") | (Kind::Openai, "/v1" | "/") => {}
        _ => return None,
    }
    let ip = match url.host()? {
        url::Host::Ipv4(ip) if ip.is_loopback() => ip,
        url::Host::Domain("localhost") => Ipv4Addr::LOCALHOST,
        _ => return None,
    };
    Some(SocketAddrV4::new(ip, url.port_or_known_default()?))
}

fn ollama_models(data: &Value) -> Result<&[Value], Failure> {
    data.get("models")
        .and_then(Value::as_array)
        .filter(|models| {
            models
                .iter()
                .all(|model| model["name"].as_str().is_some_and(|name| !name.is_empty()))
        })
        .map(Vec::as_slice)
        .ok_or(Failure::ModelProviderError)
}

fn llama_slots_idle(properties: &Value, status: &Value) -> bool {
    let Some(slots) = status.as_array() else {
        return false;
    };
    if slots.is_empty()
        || slots.len() > 1024
        || properties["total_slots"].as_u64() != Some(slots.len() as u64)
    {
        return false;
    }
    let mut ids = std::collections::HashSet::new();
    slots.iter().all(|slot| {
        slot["is_processing"] == false && slot["id"].as_u64().is_some_and(|id| ids.insert(id))
    })
}

async fn send(out: &Sender<Value>, deadline: &Invocation, event: Value) -> Result<(), Failure> {
    deadline
        .wait(out.send(event))
        .await?
        .map_err(|_| Failure::ModelCancelled)
}

fn payload(kind: Kind, input: &Value) -> Result<Value, Failure> {
    let model = input["model"]
        .as_str()
        .ok_or(Failure::InvalidModelRequest)?;
    let messages = input["messages"]
        .as_array()
        .ok_or(Failure::InvalidModelRequest)?;
    let messages = messages
        .iter()
        .map(|m| message(kind, m))
        .collect::<Result<Vec<_>, _>>()?;
    let options = &input["options"];
    let mut body = json!({"model":model,"messages":messages,"stream":true});
    if kind == Kind::Ollama {
        let mut opt = Map::new();
        for (from, to) in [
            ("context", "num_ctx"),
            ("maxTokens", "num_predict"),
            ("temperature", "temperature"),
        ] {
            if let Some(value) = options.get(from) {
                opt.insert(to.into(), value.clone());
            }
        }
        body["options"] = Value::Object(opt);
        body["keep_alive"] = json!(input["keepAlive"].as_str().unwrap_or("5m"));
        for name in ["think", "format"] {
            if let Some(v) = input.get(name) {
                body[name] = v.clone();
            }
        }
    } else {
        body["stream_options"] = json!({"include_usage":true});
        for (from, to) in [("maxTokens", "max_tokens"), ("temperature", "temperature")] {
            if let Some(v) = options.get(from) {
                body[to] = v.clone();
            }
        }
        if let Some(format) = input.get("format") {
            body["response_format"] =
                json!({"type":"json_schema","json_schema":{"name":"tool_call","schema":format}});
        }
    }
    if input["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty())
    {
        body["tools"] = input["tools"].clone();
        if kind == Kind::Openai {
            body["tool_choice"] = json!("auto");
        }
    }
    Ok(body)
}

fn message(kind: Kind, m: &Value) -> Result<Value, Failure> {
    let role = m["role"].as_str().ok_or(Failure::InvalidModelRequest)?;
    let content = m["content"].as_str().unwrap_or_default();
    let mut out = json!({"role":role,"content":content});
    if role == "tool" {
        if kind == Kind::Openai {
            out["tool_call_id"] = json!(m["tool_call_id"].as_str().unwrap_or("call_0"));
        } else if let Some(name) = m.get("tool_name") {
            out["tool_name"] = name.clone();
        }
    }
    if let Some(images) = m["images"].as_array().filter(|i| !i.is_empty()) {
        if kind == Kind::Ollama {
            out["images"] = Value::Array(images.clone());
        } else {
            let mut parts = vec![json!({"type":"text","text":content})];
            for image in images {
                let b64 = image.as_str().ok_or(Failure::InvalidModelRequest)?;
                let mime = if b64.starts_with("iVBOR") {
                    "png"
                } else if b64.starts_with("UklGR") {
                    "webp"
                } else if b64.starts_with("R0lGOD") {
                    "gif"
                } else {
                    "jpeg"
                };
                parts.push(json!({"type":"image_url","image_url":{"url":format!("data:image/{mime};base64,{b64}")}}));
            }
            out["content"] = Value::Array(parts);
        }
    }
    if let Some(calls) = m["tool_calls"].as_array().filter(|c| !c.is_empty()) {
        let mut converted = Vec::new();
        for (i, call) in calls.iter().enumerate() {
            let name = &call["function"]["name"];
            let args = &call["function"]["arguments"];
            if kind == Kind::Ollama {
                let args = if let Some(text) = args.as_str() {
                    serde_json::from_str(text).unwrap_or_else(|_| json!({}))
                } else if args.is_object() {
                    args.clone()
                } else {
                    json!({})
                };
                converted.push(json!({"function":{"name":name,"arguments":args}}));
            } else {
                let args = if let Some(s) = args.as_str() {
                    s.to_string()
                } else if args.is_null() {
                    "{}".into()
                } else {
                    args.to_string()
                };
                let id = call["id"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call_{i}"));
                converted.push(
                    json!({"id":id,"type":"function","function":{"name":name,"arguments":args}}),
                );
                if content.is_empty() {
                    out["content"] = Value::Null;
                }
            }
        }
        out["tool_calls"] = Value::Array(converted);
    }
    Ok(out)
}

pub(crate) struct StreamState {
    kind: Kind,
    start: Instant,
    first: Option<Instant>,
    pub terminal: bool,
    pub executing: bool,
    reason: Option<String>,
    calls: Vec<Value>,
    tool_frame_bytes: usize,
    output_limited: bool,
    usage: Value,
}

impl StreamState {
    pub fn new(kind: Kind, start: Instant) -> Self {
        Self {
            kind,
            start,
            first: None,
            terminal: false,
            executing: false,
            reason: None,
            calls: vec![],
            tool_frame_bytes: 0,
            output_limited: false,
            usage: Value::Null,
        }
    }
    pub fn parse(&mut self, line: &[u8]) -> Result<Vec<Value>, Failure> {
        let text = std::str::from_utf8(line)
            .map_err(|_| Failure::ModelStreamInterrupted)?
            .trim();
        if text.is_empty() {
            return Ok(vec![]);
        }
        let text = if self.kind == Kind::Openai {
            let Some(data) = text.strip_prefix("data:") else {
                return Ok(vec![]);
            };
            if data.trim() == "[DONE]" {
                self.terminal = true;
                return Ok(vec![]);
            }
            data.trim()
        } else {
            text
        };
        let d: Value = serde_json::from_str(text).map_err(|_| Failure::ModelStreamInterrupted)?;
        if !d["error"].is_null() {
            return Err(Failure::ModelProviderError);
        }
        let mut events = vec![];
        let msg = if self.kind == Kind::Ollama {
            &d["message"]
        } else {
            if let Some(u) = d.get("usage").filter(|u| !u.is_null()) {
                self.usage = u.clone();
            }
            let Some(choice) = d["choices"].get(0) else {
                return Ok(events);
            };
            if let Some(reason) = choice["finish_reason"].as_str() {
                self.reason = Some(reason.into());
            }
            choice.get("delta").unwrap_or(&choice["message"])
        };
        for (kind, value) in [
            (
                "thinking",
                msg.get("thinking")
                    .or_else(|| msg.get("reasoning_content"))
                    .or_else(|| msg.get("reasoning")),
            ),
            ("content", msg.get("content")),
        ] {
            if let Some(s) = value.and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.executing = true;
                self.first.get_or_insert_with(Instant::now);
                events.push(json!({"type":kind,"text":s}));
            }
        }
        if let Some(calls) = msg["tool_calls"].as_array().filter(|c| !c.is_empty()) {
            self.executing = true;
            self.tool_frame_bytes = self.tool_frame_bytes.saturating_add(line.len());
            if self.tool_frame_bytes > TOOL_FRAME_BYTES && !self.output_limited {
                self.output_limited = true;
                self.calls.clear();
                events.push(json!({"type":"output_limit"}));
            }
            if self.output_limited {
                // Continue reading terminal proof without accumulating more calls.
            } else if self.kind == Kind::Ollama {
                events.push(json!({"type":"tool_calls","calls":calls}));
            } else {
                for call in calls {
                    self.delta_call(call)?;
                }
            }
        }
        if self.kind == Kind::Ollama && d["done"] == true {
            self.terminal = true;
            let mut stats = json!({"evalSeconds":d["eval_duration"].as_f64().filter(|x|*x>0.0).map(|n|n/1e9),"seconds":d["total_duration"].as_f64().unwrap_or(0.0)/1e9});
            if let Some(ns) = d["prompt_eval_duration"].as_f64().filter(|x| *x > 0.0) {
                stats["promptSeconds"] = json!(ns / 1e9);
            }
            if let Some(ns) = d["load_duration"].as_f64().filter(|x| *x >= 0.0) {
                stats["loadMs"] = json!(ns / 1e6);
            }
            if let Some(n) = d.get("eval_count") {
                stats["tokens"] = n.clone();
            }
            if let Some(n) = d.get("prompt_eval_count") {
                stats["promptTokens"] = n.clone();
            }
            if !self.output_limited {
                events.push(json!({"type":"done","reason":if d["done_reason"]=="length"{"length"}else{"stop"},"stats":stats}));
            }
        }
        Ok(events)
    }
    fn delta_call(&mut self, c: &Value) -> Result<(), Failure> {
        let i = c["index"].as_u64().unwrap_or(self.calls.len() as u64);
        if i >= 256 {
            return Err(Failure::ModelStreamInterrupted);
        }
        let i = i as usize;
        self.calls.resize(self.calls.len().max(i + 1), Value::Null);
        let slot = &mut self.calls[i];
        if slot.is_null() {
            *slot = json!({"function":{"name":"","arguments":""}});
        }
        if let Some(id) = c["id"].as_str() {
            if id.len() > 512 {
                return Err(Failure::ModelStreamInterrupted);
            }
            slot["id"] = json!(id);
        }
        for key in ["name", "arguments"] {
            if let Some(v) = c["function"].get(key) {
                let part = v.as_str().map_or_else(
                    || std::borrow::Cow::Owned(v.to_string()),
                    std::borrow::Cow::Borrowed,
                );
                let Some(Value::String(existing)) = slot["function"].get_mut(key) else {
                    return Err(Failure::ModelStreamInterrupted);
                };
                if existing.len().saturating_add(part.len()) > FRAME_LIMIT {
                    return Err(Failure::ModelStreamInterrupted);
                }
                existing.push_str(&part);
            }
        }
        Ok(())
    }
    fn finish(self) -> Result<Vec<Value>, Failure> {
        if !self.terminal && self.reason.is_none() {
            return Err(Failure::ModelStreamInterrupted);
        }
        if self.output_limited {
            return Err(Failure::ModelOutputLimit);
        }
        if self.kind == Kind::Ollama {
            return Ok(vec![]);
        }
        let mut events = vec![];
        let calls = self
            .calls
            .into_iter()
            .filter(|c| !c.is_null())
            .collect::<Vec<_>>();
        if !calls.is_empty() {
            events.push(json!({"type":"tool_calls","calls":calls}));
        }
        let mut stats = json!({"evalSeconds":self.first.map(|t| t.elapsed().as_secs_f64()),"seconds":self.start.elapsed().as_secs_f64()});
        if let Some(n) = self.usage.get("completion_tokens") {
            stats["tokens"] = n.clone();
        }
        if let Some(n) = self.usage.get("prompt_tokens") {
            stats["promptTokens"] = n.clone();
        }
        events.push(json!({"type":"done","reason":if self.reason.as_deref()==Some("length"){"length"}else{"stop"},"stats":stats}));
        Ok(events)
    }
}
