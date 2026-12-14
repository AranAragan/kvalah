use crate::{Settings, delegated, payload};
use kvalah_offload::delegation::Failure;
use kvalah_offload::{Control, Error, OPERATIONS, Request, Workspace, ipc::Method};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::Duration;

const MAX_FRAME_BYTES: usize = 256 * 1024;
const MAX_PENDING: usize = 9; // one CPU worker and eight waiting calls
const PROTOCOL_VERSIONS: [&str; 5] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Id {
    Number(i64),
    Unsigned(u64),
    Text(String),
}

impl Id {
    fn parse(value: &Value) -> Option<Self> {
        match value {
            Value::Number(number) => number
                .as_i64()
                .map(Self::Number)
                .or_else(|| number.as_u64().map(Self::Unsigned)),
            Value::String(text) if text.len() <= 128 => Some(Self::Text(text.clone())),
            _ => None,
        }
    }

    fn value(&self) -> Value {
        match self {
            Self::Number(number) => (*number).into(),
            Self::Unsigned(number) => (*number).into(),
            Self::Text(text) => text.clone().into(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolCall {
    name: String,
    arguments: Option<Map<String, Value>>,
    #[serde(rename = "_meta")]
    _meta: Option<Map<String, Value>>,
}

enum Work {
    Compute(Request),
    Shared(Method, Value),
    SharedStatus(Value),
    Delegated(delegated::RequestKind, Value),
}

struct Job {
    submitted: std::time::Instant,
    id: Id,
    request: Work,
    control: Control,
}

enum Frame {
    Line(Vec<u8>),
    TooLarge,
}

enum Event {
    Inbound(Frame),
    Finished(Id, Value),
    InputClosed(io::Result<()>),
}

struct Session {
    workspace: Arc<Workspace>,
    protocol: Option<&'static str>,
    pending: HashMap<Id, Control>,
    timeout: Duration,
    mode: payload::Mode,
    max_chars: usize,
    jobs: SyncSender<Job>,
    delegation_timeout: Option<Duration>,
    uses_service: bool,
}

// This event loop is the linearization point. A notification processed
// before completion suppresses the response even when CPU work is complete.
// A later notification cannot retract bytes already written to stdout.
fn finish(pending: &mut HashMap<Id, Control>, id: Id, value: Value) -> Option<Value> {
    pending
        .remove(&id)
        .filter(|c| !c.is_cancelled())
        .map(|_| success(&id, value))
}
fn cancel(pending: &HashMap<Id, Control>, id: &Id) {
    if let Some(control) = pending.get(id) {
        control.cancel();
    }
}

pub(crate) fn serve(settings: Settings) -> io::Result<()> {
    let Settings {
        workspace,
        payload: mode,
        max_chars,
        timeout,
        delegated,
    } = settings;
    let delegation_timeout = delegated.as_ref().map(|bridge| bridge.timeout);
    let uses_service = delegated.as_ref().is_some_and(delegated::Bridge::is_shared);
    let (events, incoming) = mpsc::sync_channel(8);
    let (jobs, work) = mpsc::sync_channel::<Job>(MAX_PENDING);
    let results = events.clone();
    let workspace = Arc::new(workspace);
    let worker_workspace = workspace.clone();
    let worker = thread::Builder::new()
        .name("offload-cpu".into())
        .spawn(move || {
            while let Ok(job) = work.recv() {
                let queue = job.submitted.elapsed();
                let result = match job.request {
                    Work::Compute(request) => worker_workspace
                        .execute(request, &job.control)
                        .map_err(Failure::from),
                    Work::SharedStatus(mut local) => delegated
                        .as_ref()
                        .ok_or(Failure::ModelUnavailable)
                        .and_then(|bridge| {
                            bridge.call(&worker_workspace, Method::Status, json!({}), &job.control)
                        })
                        .map(|service| {
                            local["capabilities"]["computeService"] = json!(true);
                            local["analysisCache"] = service["analysisCache"].clone();
                            local["service"] = service["service"].clone();
                            local
                        }),
                    Work::Shared(method, args) => delegated
                        .as_ref()
                        .ok_or(Failure::ModelUnavailable)
                        .and_then(|bridge| {
                            bridge.call(&worker_workspace, method, args, &job.control)
                        }),
                    Work::Delegated(kind, args) => delegated
                        .as_ref()
                        .ok_or(Failure::ModelUnavailable)
                        .and_then(|bridge| kind.run(bridge, &worker_workspace, args, &job.control)),
                };
                let encoded = std::time::Instant::now();
                let value = match result
                    .and_then(|value| job.control.check().map(|()| value).map_err(Failure::from))
                {
                    Ok(value) => payload::success(value, mode, max_chars),
                    Err(err) => payload::failure(err.code(), err.message()),
                };
                if let Some(mut stages) = job.control.stage_nanos() {
                    stages["queue"] = json!(queue.as_nanos());
                    stages["payload"] = json!(encoded.elapsed().as_nanos());
                    eprintln!("offload_ns {stages}");
                }
                if results.send(Event::Finished(job.id, value)).is_err() {
                    break;
                }
            }
        })?;

    let reader = thread::Builder::new()
        .name("offload-stdio".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            let result = loop {
                match read_frame(&mut input) {
                    Ok(Some(frame)) => {
                        if events.send(Event::Inbound(frame)).is_err() {
                            break Ok(());
                        }
                    }
                    Ok(None) => break Ok(()),
                    Err(err) => break Err(err),
                }
            };
            let _ = events.send(Event::InputClosed(result));
        })?;

    let mut session = Session {
        workspace,
        protocol: None,
        pending: HashMap::new(),
        timeout,
        mode,
        max_chars,
        jobs,
        delegation_timeout,
        uses_service,
    };
    let env_stage = std::env::var("KVALAH_OFFLOAD_STAGE_TIMES").ok();
    let stdout = io::stdout();
    let mut output = io::BufWriter::new(stdout.lock());
    let outcome = loop {
        let response = match incoming.recv() {
            Ok(Event::Inbound(frame)) => session.frame(frame),
            Ok(Event::Finished(id, value)) => finish(&mut session.pending, id, value),
            Ok(Event::InputClosed(result)) => break result,
            Err(_) => break Ok(()),
        };
        if let Some(message) = response {
            let start = std::time::Instant::now();
            let serialized = message.to_string();
            let elapsed = start.elapsed();
            let writing = std::time::Instant::now();
            let sent = output
                .write_all(serialized.as_bytes())
                .and_then(|()| output.write_all(b"\n"))
                .and_then(|()| output.flush());
            if matches!(env_stage.as_deref(), Some("1" | "serial")) {
                eprintln!(
                    "wire_ns {}",
                    json!({"serialize":elapsed.as_nanos(),"flush":writing.elapsed().as_nanos(),"bytes":serialized.len()+1})
                );
            }
            if sent.is_err() {
                break sent;
            }
        }
    };

    for control in session.pending.values() {
        control.cancel();
    }
    drop(session);
    drop(incoming);
    let stopped = worker
        .join()
        .map_err(|_| io::Error::other("CPU worker failed"));
    // stdin can still be open when the client has broken the stdout pipe.
    // That one blocking read ends with the process. The CPU worker is joined.
    if reader.is_finished() {
        let _ = reader.join();
    }
    outcome.and(stopped)
}

impl Session {
    fn frame(&mut self, frame: Frame) -> Option<Value> {
        let Frame::Line(line) = frame else {
            return Some(rpc_error(
                None,
                -32700,
                "Input frame exceeds the stdio limit.",
            ));
        };
        let message: Value = match serde_json::from_slice(&line) {
            Ok(message) => message,
            Err(_) => return Some(rpc_error(None, -32700, "Invalid JSON.")),
        };
        let valid = message["jsonrpc"] == "2.0" && message["method"].is_string();
        if !valid {
            return Some(rpc_error(None, -32600, "Invalid JSON-RPC request."));
        }
        let method = message["method"].as_str()?;
        let params = message.get("params");
        let Some(raw_id) = message.get("id") else {
            if method == "notifications/cancelled"
                && let Some(id) = params.and_then(|p| p.get("requestId")).and_then(Id::parse)
            {
                cancel(&self.pending, &id);
            }
            return None;
        };
        let Some(id) = Id::parse(raw_id) else {
            return Some(rpc_error(None, -32600, "Invalid request ID."));
        };
        if self.pending.contains_key(&id) {
            return Some(rpc_error(None, -32600, "Request ID is already in use."));
        }
        if params.is_some_and(|p| !p.is_object()) {
            return Some(rpc_error(Some(&id), -32602, "Expected object parameters."));
        }
        self.request(&id, method, params)
    }

    fn request(&mut self, id: &Id, method: &str, params: Option<&Value>) -> Option<Value> {
        if method == "initialize" {
            return Some(self.initialize(id, params));
        }
        if method == "ping" {
            return Some(success(id, json!({})));
        }
        if self.protocol.is_none() {
            return Some(rpc_error(
                Some(id),
                -32002,
                "Initialize MCP before calling tools.",
            ));
        }
        match method {
            "tools/list" => Some(success(id, tools(self.delegation_timeout.is_some()))),
            "tools/call" => self.call(id, params),
            _ => Some(rpc_error(Some(id), -32601, "Unknown MCP method.")),
        }
    }

    fn initialize(&mut self, id: &Id, params: Option<&Value>) -> Value {
        if self.protocol.is_some() {
            return rpc_error(Some(id), -32600, "MCP session is already initialized.");
        }
        let Some(params) = params else {
            return rpc_error(Some(id), -32602, "Missing initialization parameters.");
        };
        let Some(protocol) = params["protocolVersion"].as_str() else {
            return rpc_error(Some(id), -32602, "Missing protocol version.");
        };
        if !params["capabilities"].is_object()
            || !params["clientInfo"]["name"].is_string()
            || !params["clientInfo"]["version"].is_string()
        {
            return rpc_error(Some(id), -32602, "Invalid MCP client information.");
        }
        let negotiated = PROTOCOL_VERSIONS
            .iter()
            .find(|&&version| version == protocol)
            .copied()
            .unwrap_or(PROTOCOL_VERSIONS[0]);
        self.protocol = Some(negotiated);
        success(
            id,
            json!({
                "protocolVersion":negotiated,
                "capabilities":{"tools":{}},
                "serverInfo":{"name":"kvalah-offload-mcp","title":"Kvalah Compute Offload (Rust)",
                              "version":env!("CARGO_PKG_VERSION")},
                "instructions":if self.delegation_timeout.is_some() {
                    "Read-only deterministic tools and opt-in local model drafts. Verify any model draft before acting."
                } else {
                    "Read-only deterministic workspace tools. All eight deterministic operations run locally on the CPU."
                }
            }),
        )
    }

    fn call(&mut self, id: &Id, params: Option<&Value>) -> Option<Value> {
        if params
            .and_then(|p| p.get("arguments"))
            .is_some_and(Value::is_null)
        {
            return Some(rpc_error(Some(id), -32602, "Invalid tool arguments."));
        }
        let call: ToolCall = match params.cloned().and_then(|p| serde_json::from_value(p).ok()) {
            Some(call) => call,
            None => return Some(rpc_error(Some(id), -32602, "Invalid tool parameters.")),
        };
        let arguments = call.arguments.unwrap_or_default();
        if call.name == "kvalah_status" && (!self.uses_service || !arguments.is_empty()) {
            let result = if arguments.is_empty() {
                payload::success(self.status(), self.mode, self.max_chars)
            } else {
                tool_error(Error::InvalidArguments)
            };
            return Some(success(id, result));
        }
        let (request, control) = if call.name == "kvalah_status" {
            (
                Work::SharedStatus(self.status()),
                Control::new(self.timeout),
            )
        } else if call.name == "kvalah_compute" {
            let input = Value::Object(arguments);
            let request = if self.uses_service {
                Work::Shared(Method::Compute, input)
            } else {
                match Request::parse(input) {
                    Ok(request) => Work::Compute(request),
                    Err(err) => return Some(success(id, tool_error(err))),
                }
            };
            (request, Control::new(self.timeout))
        } else {
            let (Some(timeout), Some(kind)) = (
                self.delegation_timeout,
                delegated::RequestKind::from_name(&call.name),
            ) else {
                return Some(rpc_error(Some(id), -32602, "Unknown tool."));
            };
            (
                Work::Delegated(kind, Value::Object(arguments)),
                Control::for_delegation(timeout),
            )
        };
        if self.pending.len() >= MAX_PENDING
            || self
                .jobs
                .try_send(Job {
                    submitted: std::time::Instant::now(),
                    id: id.clone(),
                    request,
                    control: control.clone(),
                })
                .is_err()
        {
            return Some(success(
                id,
                payload::failure("BUSY", "The deterministic request queue is full."),
            ));
        }
        self.pending.insert(id.clone(), control);
        None
    }

    fn status(&self) -> Value {
        let mut status = json!({
            "version":env!("CARGO_PKG_VERSION"),
            "backend":"rust",
            "protocolVersion":self.protocol,
            "workspace":true,
            "readOnly":true,
            "deterministic":{"enabled":true,"ops":OPERATIONS},
            "analyzers":{
                "syntactic":{"engine":"tree-sitter","languages":["javascript","jsx","typescript","tsx"]},
                "approximate":{"engine":"line-patterns","languages":["python","rust","go","java","kotlin","csharp"]},
                "references":"textual","typeResolved":false,"graph":"workspace-static"
            },
            "capabilities":{"stdio":true,"cancellation":true,"localModel":self.delegation_timeout.is_some(),
                            "computeService":false,"shell":false},
            "limits":{"activeCpu":1,"pending":MAX_PENDING,"requestBytes":MAX_FRAME_BYTES,
                      "payloadMode":self.mode.name(),"payloadChars":self.max_chars,
                      "timeoutMs":self.timeout.as_millis() as u64,
                      "files":kvalah_offload::MAX_FILES,
                      "entries":kvalah_offload::MAX_ENTRIES,
                      "scanBytes":kvalah_offload::MAX_SCAN_BYTES,
                      "textFileBytes":kvalah_offload::TEXT_FILE_BYTES,
                      "hashFileBytes":kvalah_offload::HASH_FILE_BYTES,
                      "astFileBytes":kvalah_offload::AST_FILE_BYTES,
                      "astNodes":kvalah_offload::AST_NODE_LIMIT,
                      "astItemsPerKind":kvalah_offload::AST_ITEM_LIMIT,
                      "indexFiles":kvalah_offload::MAX_INDEXED_FILES,
                      "graphImportSpecifiers":kvalah_offload::MAX_GRAPH_IMPORTS}
        });
        if let Some(cache) = self.workspace.analysis_cache_stats() {
            status["analysisCache"] = json!(cache);
        }
        status
    }
}

fn success(id: &Id, value: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id.value(),"result":value})
}

fn tool_error(error: Error) -> Value {
    payload::failure(error.code(), error.message())
}

fn rpc_error(id: Option<&Id>, code: i32, message: &'static str) -> Value {
    json!({"jsonrpc":"2.0","id":id.map(Id::value),"error":{"code":code,"message":message}})
}

fn tools(with_delegation: bool) -> Value {
    let annotations = json!({
        "readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false
    });
    let mut definition = json!({"tools":[
        {"name":"kvalah_status","title":"Kvalah: status",
         "description":"Capabilities and limits of the native read-only workspace server.",
         "annotations":annotations,
         "inputSchema":{"type":"object","properties":{},"additionalProperties":false}},
        {"name":"kvalah_compute","title":"Kvalah: deterministic compute (no LLM)",
         "description":"Search, outline, symbols, textual references, dependency graph, hash, stats and TODO within the granted workspace.",
         "annotations":annotations,
         "inputSchema":{"type":"object","additionalProperties":false,"required":["op"],
             "properties":{
                "op":{"type":"string","enum":OPERATIONS},
                "pattern":{"type":"string","minLength":1,"maxLength":300},
                "regex":{"type":"boolean"},
                "caseSensitive":{"type":"boolean"},
                "glob":{"type":"string","maxLength":200},
                "contextLines":{"type":"integer","minimum":0,"maximum":5},
                "path":{"type":"string","description":"Relative file for outline or a dependency view."},
                "name":{"type":"string","maxLength":300,"description":"Symbol filter or whole-word textual reference."},
                "fuzzy":{"type":"boolean"},
                "full":{"type":"boolean"},
                "paths":{"type":"array","items":{"type":"string"},"maxItems":kvalah_offload::MAX_PATHS},
                "maxResults":{"type":"integer","minimum":1,"maximum":5000}
             }}}
    ]});
    if with_delegation {
        definition["tools"]
            .as_array_mut()
            .expect("tool schema array")
            .extend(delegated::tools());
    }
    definition
}

fn read_frame(input: &mut impl BufRead) -> io::Result<Option<Frame>> {
    let mut line = Vec::new();
    let mut too_large = false;
    loop {
        let bytes = input.fill_buf()?;
        if bytes.is_empty() {
            return Ok(None); // stdio requires a newline delimiter
        }
        let end = bytes.iter().position(|&b| b == b'\n');
        let n = end.unwrap_or(bytes.len());
        if n > MAX_FRAME_BYTES - line.len() {
            too_large = true;
            line.clear();
        }
        if !too_large {
            line.extend_from_slice(&bytes[..n]);
        }
        input.consume(n + usize::from(end.is_some()));
        if end.is_some() {
            if too_large {
                return Ok(Some(Frame::TooLarge));
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Some(Frame::Line(line)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_and_completion_linearize_in_dequeue_order() {
        for cancel_first in [true, false] {
            let id = Id::Number(138);
            let other = Id::Text("138".into());
            let mut pending = HashMap::from([
                (id.clone(), Control::new(Duration::from_secs(10))),
                (other.clone(), Control::new(Duration::from_secs(10))),
            ]);
            if cancel_first {
                cancel(&pending, &id);
                cancel(&pending, &id);
            }
            let reply = finish(&mut pending, id.clone(), json!(1));
            if !cancel_first {
                cancel(&pending, &id);
            }
            assert_eq!(reply.is_none(), cancel_first);
            assert!(finish(&mut pending, id, json!(2)).is_none());
            assert!(finish(&mut pending, other, json!(3)).is_some());
        }
    }

    #[test]
    fn completion_already_queued_still_obeys_a_prior_cancellation() {
        let id = Id::Number(1);
        let control = Control::new(Duration::from_secs(10));
        let mut pending = HashMap::from([(id.clone(), control.clone())]);
        let (tx, rx) = mpsc::sync_channel(1);
        thread::scope(|s| {
            let tx_id = id.clone();
            s.spawn(move || {
                tx.send((tx_id, json!("ready"))).unwrap();
            });
            let (finished, value) = rx.recv().unwrap();
            cancel(&pending, &id);
            assert!(control.is_cancelled());
            assert!(finish(&mut pending, finished, value).is_none());
            assert!(pending.is_empty());
        })
    }

    #[test]
    fn drops_an_oversized_frame_and_preserves_the_next_frame() {
        let mut bytes = vec![b'a'; MAX_FRAME_BYTES + 1];
        bytes.extend(b"\n{}\r\nunfinished");
        let mut input = io::Cursor::new(bytes);
        assert!(matches!(
            read_frame(&mut input).unwrap(),
            Some(Frame::TooLarge)
        ));
        match read_frame(&mut input).unwrap() {
            Some(Frame::Line(line)) => assert_eq!(line, b"{}"),
            _ => panic!("next frame lost"),
        }
        assert!(read_frame(&mut input).unwrap().is_none());
    }
}
