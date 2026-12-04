//! Native authenticated peer requests terminate at a configured loopback model server.
use crate::peer::{PeerFuture, PeerResponse, WorkloadRequest, error, response};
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
    net::{Ipv4Addr, SocketAddr},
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
    fn complete(
        self: Box<Self>,
        terminal_observed: bool,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

pub type AcquirePermit = Arc<
    dyn Fn(Instant) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn Permit>>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct LoopbackProxy {
    endpoint: Url,
    key: Option<header::HeaderValue>,
    client: reqwest::Client,
}

impl LoopbackProxy {
    pub fn new(endpoint: &str, key: &str) -> io::Result<Self> {
        let endpoint = Url::parse(endpoint).map_err(io::Error::other)?;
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
        {
            return Err(io::Error::other(
                "peer workloads require a configured loopback provider",
            ));
        }
        let client = reqwest::Client::builder()
            .resolve("localhost", SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(io::Error::other)?;
        let key = if key.is_empty() {
            None
        } else {
            let mut value = header::HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(io::Error::other)?;
            value.set_sensitive(true);
            Some(value)
        };
        Ok(Self {
            endpoint,
            key,
            client,
        })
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
        let mut outgoing = self
            .client
            .request(request.method, target)
            .header(header::CONTENT_TYPE, content_type)
            .body(body);
        if let Some(key) = self.key.clone() {
            outgoing = outgoing.header(header::AUTHORIZATION, key);
        }
        let permit = if request.generation {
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
        let upstream = match timeout_at(request.deadline, outgoing.send()).await {
            Ok(Ok(upstream)) => upstream,
            other => {
                if let Some(permit) = permit {
                    permit.complete(false).await;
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
    openai: bool,
    done: bool,
}

impl Terminal {
    fn observe(&mut self, chunk: &[u8]) {
        if self.done {
            return;
        }
        for byte in chunk {
            if *byte == b'\n' {
                if !self.invalid {
                    let line = self.line.trim_ascii();
                    self.done = if self.openai {
                        line == b"data: [DONE]"
                    } else {
                        serde_json::from_slice::<serde_json::Value>(line)
                            .is_ok_and(|v| v["done"] == true)
                    };
                    if self.done {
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
    mut upstream: reqwest::Response,
    output: mpsc::Sender<io::Result<Bytes>>,
    deadline: Instant,
    permit: Option<Box<dyn Permit>>,
    openai: bool,
) {
    let mut terminal = Terminal {
        line: Vec::new(),
        invalid: false,
        openai,
        done: false,
    };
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
                if permit.is_some() {
                    terminal.observe(&chunk);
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
        permit.complete(terminal.done).await;
    }
    if let Some(error) = failure {
        // Closing the response on a failed stream is mandatory even for a
        // stalled downstream. A bounded send preserves the terminal error.
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(1), output.send(Err(error))).await;
    }
}
