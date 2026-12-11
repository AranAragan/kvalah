use super::{Dispatch, LocalExecution, ObserveExecution};
use crate::Failure;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{HeaderMap, StatusCode, body::Incoming, client::conn::http1, header};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, time::Duration};
use tokio::{net::TcpStream, task::JoinHandle};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchIntent {
    request: [u8; 16],
    pub instance: Option<LocalExecution>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "stage", content = "request")]
pub enum DispatchEvidence {
    NotDispatched,
    Intent(DispatchIntent),
    Accepted(DispatchIntent),
    Observed(DispatchIntent),
    Terminal,
    CancellationPending {
        intent: DispatchIntent,
        observed: bool,
    },
}

#[derive(Default)]
pub(crate) struct Attempt {
    pub status: Dispatch,
    intent: Option<DispatchIntent>,
    observed: bool,
}

impl Attempt {
    pub fn begin(
        &mut self,
        instance: Option<LocalExecution>,
        observer: &mut Option<ObserveExecution<'_>>,
    ) -> Result<(), Failure> {
        self.intent = None;
        self.observed = false;
        if let Some(persist) = observer {
            let mut request = [0; 16];
            getrandom::fill(&mut request).map_err(|_| Failure::ModelStreamInterrupted)?;
            let intent = DispatchIntent { request, instance };
            // This write must finish before any bytes of the HTTP request.
            persist(DispatchEvidence::Intent(intent))?;
            self.intent = Some(intent);
        }
        self.status = Dispatch::Unconfirmed;
        Ok(())
    }

    pub fn observed(&mut self, observer: &mut Option<ObserveExecution<'_>>) -> Result<(), Failure> {
        if !self.observed
            && let Some(intent) = self.intent
            && let Some(persist) = observer
        {
            persist(DispatchEvidence::Observed(intent))?;
            self.observed = true;
        }
        Ok(())
    }

    fn accepted(&self, observer: &mut Option<ObserveExecution<'_>>) -> Result<(), Failure> {
        if let Some(intent) = self.intent
            && let Some(persist) = observer
        {
            persist(DispatchEvidence::Accepted(intent))?;
        }
        Ok(())
    }

    pub fn headers(
        &self,
        upstream: &Upstream,
        observer: &mut Option<ObserveExecution<'_>>,
    ) -> Result<(), Failure> {
        if upstream.status().is_success() {
            self.accepted(observer)?;
        }
        Ok(())
    }

    pub fn terminal(&mut self, observer: &mut Option<ObserveExecution<'_>>) -> Result<(), Failure> {
        if self.status != Dispatch::Terminal {
            self.status = Dispatch::Terminal;
            if let Some(persist) = observer {
                persist(DispatchEvidence::Terminal)?;
            }
        }
        Ok(())
    }
}

pub(crate) enum Upstream {
    Generic(reqwest::Response),
    Bound {
        response: hyper::Response<Incoming>,
        _connection: Connection,
    },
}

impl Upstream {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Generic(response) => response.status(),
            Self::Bound { response, .. } => response.status(),
        }
    }

    pub fn headers(&self) -> &HeaderMap {
        match self {
            Self::Generic(response) => response.headers(),
            Self::Bound { response, .. } => response.headers(),
        }
    }

    pub async fn chunk(&mut self) -> Result<Option<Bytes>, Failure> {
        match self {
            Self::Generic(response) => response.chunk().await.map_err(|error| {
                if error.is_timeout() {
                    Failure::ModelTimeout
                } else {
                    Failure::ModelStreamInterrupted
                }
            }),
            Self::Bound { response, .. } => {
                while let Some(frame) = response.body_mut().frame().await {
                    if let Ok(data) = frame
                        .map_err(|_| Failure::ModelStreamInterrupted)?
                        .into_data()
                    {
                        return Ok(Some(data));
                    }
                }
                Ok(None)
            }
        }
    }
}

pub(crate) struct Connection(JoinHandle<()>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) async fn bound(
    request: reqwest::Request,
    defaults: &HeaderMap,
    expected: LocalExecution,
    before_send: impl FnOnce() -> Result<(), Failure>,
) -> Result<Upstream, Failure> {
    let stream = TcpStream::connect(expected.address)
        .await
        .map_err(|_| Failure::ModelConnectionLost)?;
    let SocketAddr::V4(local) = stream
        .local_addr()
        .map_err(|_| Failure::ModelConnectionLost)?
    else {
        return Err(Failure::ModelConnectionLost);
    };
    // A TCP connection can never become a connection to a new process after
    // the captured server socket closes. Verify the connected tuple, not the
    // port's listener, before granting this identity recovery authority.
    let cutoff = tokio::time::Instant::now() + Duration::from_millis(250);
    loop {
        match kvalah_platform::local_connection(expected.address, local) {
            Ok(Some(owner)) if owner.pid == expected.pid && owner.created == expected.created => {
                break;
            }
            Ok(None) if tokio::time::Instant::now() < cutoff => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            _ => return Err(Failure::ModelConnectionLost),
        }
    }
    let url = request.url();
    let target = &url[url::Position::BeforePath..url::Position::AfterQuery];
    let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
    let mut outgoing = hyper::Request::builder()
        .method(request.method().clone())
        .uri(target)
        .header(header::HOST, host)
        .header(header::CONNECTION, "close")
        .body(Full::new(
            request
                .body()
                .and_then(reqwest::Body::as_bytes)
                .map_or_else(Bytes::new, Bytes::copy_from_slice),
        ))
        .map_err(|_| Failure::InvalidModelRequest)?;
    outgoing.headers_mut().extend(defaults.clone());
    outgoing.headers_mut().extend(request.headers().clone());
    let (mut sender, driver) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| Failure::ModelConnectionLost)?;
    let driver = Connection(tokio::spawn(async move {
        let _ = driver.await;
    }));
    before_send()?;
    let response = sender
        .send_request(outgoing)
        .await
        .map_err(|_| Failure::ModelConnectionLost)?;
    Ok(Upstream::Bound {
        response,
        _connection: driver,
    })
}
