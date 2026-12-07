//! Native authenticated peer requests terminate at a configured loopback model server.
use crate::peer::{PeerFuture, PeerResponse, WorkloadRequest, error, response};
use crate::{
    Failure,
    provider::{
        Dispatch, DispatchEvidence, Endpoint, Kind, ObserveExecution, Provider, StreamState,
        dispatch::{Attempt, Upstream},
    },
};
use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::{
    Response, StatusCode,
    body::{Body, Frame},
    header,
};
use serde_json::json;
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout_at},
};
use url::Url;

const INPUT_LIMIT: usize = 16 << 20;
const LINE_LIMIT: usize = 2 << 20;

/// Dropping a permit prior to a positive terminal observation must preserve
/// the Desktop owner's fencing semantics for an unconfirmed engine.
pub trait Permit: Send {
    fn record(&mut self, _evidence: DispatchEvidence) -> Result<(), Failure> {
        Ok(())
    }

    fn complete(self: Box<Self>, dispatch: Dispatch) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

pub type AcquirePermit = Arc<
    dyn Fn(Instant) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn Permit>>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct LoopbackProxy {
    endpoint: Url,
    provider: Provider,
}

impl LoopbackProxy {
    pub fn new(config: Endpoint) -> io::Result<Self> {
        let endpoint = Url::parse(&config.base).map_err(io::Error::other)?;
        let valid_host = match endpoint.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain("localhost")) => true,
            _ => false,
        };
        if !valid_host
            || !matches!(endpoint.scheme(), "http" | "https")
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || !config.peer_token.is_empty()
        {
            return Err(io::Error::other(
                "peer workloads require a configured loopback provider",
            ));
        }
        let provider = Provider::open_peer_upstream(config)
            .map_err(|_| io::Error::other("invalid local provider"))?;
        Ok(Self { endpoint, provider })
    }

    pub fn provider(&self) -> &Provider {
        &self.provider
    }

    pub fn run(&self, request: WorkloadRequest, acquire: Option<AcquirePermit>) -> PeerFuture {
        let local = self.clone();
        Box::pin(async move { local.forward(request, acquire).await })
    }

    async fn forward(
        &self,
        request: WorkloadRequest,
        acquire: Option<AcquirePermit>,
    ) -> PeerResponse {
        if !matches!(
            request.path.as_str(),
            "api/tags"
                | "api/ps"
                | "api/version"
                | "api/show"
                | "api/chat"
                | "models"
                | "chat/completions"
        ) {
            return error(StatusCode::NOT_FOUND, "not allowed");
        }
        let target = match Url::parse(&format!(
            "{}/{}",
            self.endpoint.as_str().trim_end_matches('/'),
            request.path
        )) {
            Ok(target) => target,
            Err(_) => return error(StatusCode::BAD_REQUEST, "invalid local provider route"),
        };
        // The route was validated by PeerService. Preserve parameters without
        // allowing them to affect the configured provider URL.
        let mut target = target;
        target.set_query(request.request.uri().query());
        let content_type = request
            .request
            .headers()
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| header::HeaderValue::from_static("application/json"));
        let body = match timeout_at(
            request.deadline,
            Limited::new(request.request.into_body(), INPUT_LIMIT).collect(),
        )
        .await
        {
            Ok(Ok(body)) => body.to_bytes(),
            Ok(Err(_)) => {
                return error(StatusCode::PAYLOAD_TOO_LARGE, "invalid model request body");
            }
            Err(_) => return deadline_error(request.generation),
        };
        let mut outgoing = reqwest::Request::new(request.method, target);
        outgoing
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
        *outgoing.body_mut() = Some(body.into());
        let mut permit = if request.generation {
            let Some(acquire) = acquire else {
                return unavailable();
            };
            match timeout_at(request.deadline, acquire(request.deadline)).await {
                Ok(Ok(permit)) => Some(permit),
                Ok(Err(_)) => return unavailable(),
                Err(_) => return deadline_error(true),
            }
        } else {
            None
        };
        let mut attempt = Attempt::default();
        let dispatched = {
            let mut persist = |evidence| permit.as_mut().expect("tracked request").record(evidence);
            let mut observer: Option<ObserveExecution<'_>> = if request.generation {
                Some(&mut persist)
            } else {
                None
            };
            timeout_at(
                request.deadline,
                self.provider
                    .send_http(outgoing, &mut attempt, &mut observer),
            )
            .await
        };
        let upstream = match dispatched {
            Ok(Ok(upstream)) => upstream,
            other => {
                if let Some(permit) = permit {
                    permit.complete(attempt.status).await;
                }
                return match other {
                    Err(_) => deadline_error(request.generation),
                    _ => error(StatusCode::BAD_GATEWAY, "local model server unreachable"),
                };
            }
        };
        let status = upstream.status();
        let content_type = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| header::HeaderValue::from_static("application/json"));
        let (output, input) = mpsc::channel(4);
        tokio::spawn(pump(
            upstream,
            output,
            request.deadline,
            permit,
            attempt,
            request.path == "chat/completions",
        ));
        Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CACHE_CONTROL, "no-store")
            .body(Stream(input).boxed_unsync())
            .expect("valid local provider proxy response")
    }
}

fn unavailable() -> PeerResponse {
    response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"code":"RESOURCE_UNAVAILABLE"}),
    )
}

fn deadline_error(generation: bool) -> PeerResponse {
    if generation {
        response(StatusCode::GATEWAY_TIMEOUT, json!({"code":"MODEL_TIMEOUT"}))
    } else {
        error(StatusCode::GATEWAY_TIMEOUT, "local model server timed out")
    }
}

struct Stream(mpsc::Receiver<io::Result<Bytes>>);
impl Body for Stream {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        self.0
            .poll_recv(cx)
            .map(|item| item.map(|result| result.map(Frame::data)))
    }
}

struct Terminal {
    line: Vec<u8>,
    invalid: bool,
    state: StreamState,
}

impl Terminal {
    fn observe(&mut self, chunk: &[u8]) {
        if self.state.terminal {
            return;
        }
        for byte in chunk {
            if *byte == b'\n' {
                if !self.invalid {
                    let _ = self.state.parse(&self.line);
                    if self.state.terminal {
                        break;
                    }
                }
                self.line.clear();
                self.invalid = false;
            } else if self.line.len() < LINE_LIMIT {
                self.line.push(*byte);
            } else {
                self.invalid = true;
            }
        }
    }
}

async fn pump(
    mut upstream: Upstream,
    output: mpsc::Sender<io::Result<Bytes>>,
    deadline: Instant,
    mut permit: Option<Box<dyn Permit>>,
    mut attempt: Attempt,
    openai: bool,
) {
    let mut terminal = Terminal {
        line: Vec::new(),
        invalid: false,
        state: StreamState::new(
            if openai { Kind::Openai } else { Kind::Ollama },
            std::time::Instant::now(),
        ),
    };
    let successful = upstream.status().is_success();
    let mut failure = None;
    loop {
        let next = tokio::select! {
            biased;
            _ = output.closed() => break,
            next = timeout_at(deadline,upstream.chunk()) => next,
        };
        match next {
            Ok(Ok(None)) => break,
            Ok(Ok(Some(chunk))) => {
                if successful && let Some(permit) = permit.as_mut() {
                    terminal.observe(&chunk);
                    let mut persist = |evidence| permit.record(evidence);
                    let mut observer: Option<ObserveExecution<'_>> = Some(&mut persist);
                    let recorded = if terminal.state.terminal {
                        attempt.terminal(&mut observer)
                    } else if terminal.state.executing {
                        attempt.observed(&mut observer)
                    } else {
                        Ok(())
                    };
                    if recorded.is_err() {
                        failure = Some(io::Error::other(
                            "peer execution state could not be recorded",
                        ));
                        break;
                    }
                }
                if !matches!(
                    timeout_at(deadline, output.send(Ok(chunk))).await,
                    Ok(Ok(()))
                ) {
                    failure = Some(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "peer stream budget exhausted",
                    ));
                    break;
                }
            }
            Ok(Err(_)) => {
                failure = Some(io::Error::other("local model stream interrupted"));
                break;
            }
            Err(_) => {
                failure = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "peer stream budget exhausted",
                ));
                break;
            }
        }
    }
    drop(upstream);
    if let Some(permit) = permit {
        permit.complete(attempt.status).await;
    }
    if let Some(error) = failure {
        // Closing the response on a failed stream is mandatory even for a
        // stalled downstream. A bounded send preserves the terminal error.
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(1), output.send(Err(error))).await;
    }
}
