use crate::{
    CancellationToken, Diagnostic, Limits, TransportError,
    client::{HttpBody, PART_READ_LIMIT, full},
    tls::provider,
    traffic::TrafficController,
};
use bytes::Bytes;
use http_body_util::{BodyExt, LengthLimitError, Limited, StreamBody};
use hyper::{Method, Uri, body::Frame, header};
use hyper::{
    Request, Response,
    rt::{Sleep, Timer},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::TlsAcceptor;

#[derive(Clone)]
struct HeaderTimer {
    ordinary: Duration,
    after_data: Arc<AtomicBool>,
}

impl HeaderTimer {
    fn budget(&self) -> Duration {
        if self.after_data.load(Ordering::Relaxed) {
            self.ordinary.max(PART_READ_LIMIT)
        } else {
            self.ordinary
        }
    }
}

impl Timer for HeaderTimer {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Sleep>> {
        self.sleep_until(self.now() + duration)
    }

    fn sleep_until(&self, deadline: Instant) -> Pin<Box<dyn Sleep>> {
        // Hyper starts reading the next header once the prior response
        // is queued. The Data client may still be draining it over TCP.
        TokioTimer::new().sleep_until(deadline + self.budget().saturating_sub(self.ordinary))
    }
}

/// HTTPS listener with an explicit bind scope. Request authentication remains
/// the responsibility of the application handler.
pub struct LocalServer {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    key_exchange: crate::tls::KeyExchange,
    certificate_digest: [u8; 32],
    limits: Limits,
    header_timeout: Duration,
    access: Access,
    traffic: Option<TrafficController>,
}

enum Access {
    Loopback,
    Peers(Vec<Ipv4Addr>),
    PrivateCoordinator,
}

impl Access {
    fn allows(&self, source: IpAddr) -> bool {
        match self {
            Self::Loopback => source.is_loopback(),
            Self::Peers(peers) => matches!(source, IpAddr::V4(ip) if peers.contains(&ip)),
            Self::PrivateCoordinator => matches!(source, IpAddr::V4(ip) if ip.is_private()),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Ingress {
    pub body_limit: usize,
    pub transfer: bool,
    pub require_length: bool,
    pub managed_upload: bool,
}

#[derive(Clone, Copy)]
pub struct ServerCapacity {
    pub connections: usize,
    pub requests: usize,
    pub transfers: usize,
}

/// Bounds delivery of a response after its application authority was checked.
#[derive(Clone)]
pub struct TransferAuthority {
    expires: tokio::time::Instant,
    cancel: CancellationToken,
}

/// Application-authenticated owner of a response body. This stays inside the
/// server and is never serialized to the remote peer.
#[derive(Clone)]
pub struct TransferSource(pub String);

impl TransferAuthority {
    pub fn new(lifetime: Duration, cancel: CancellationToken) -> Self {
        Self {
            expires: tokio::time::Instant::now() + lifetime,
            cancel,
        }
    }
}

#[derive(Clone)]
struct ServerSlots {
    transfers: Arc<Semaphore>,
    requests: Arc<Semaphore>,
    traffic: Option<TrafficController>,
    profile: bool,
}

struct BodyTrace {
    last_frame: Option<Instant>,
    consumer_wait_us: u128,
    pacing_wait_us: u128,
    frames: u64,
    released_bytes: usize,
}

impl Drop for BodyTrace {
    fn drop(&mut self) {
        eprintln!(
            "{}",
            serde_json::json!({
                "server_body_trace": true, "frames": self.frames, "released_bytes": self.released_bytes,
                "consumer_wait_us": self.consumer_wait_us, "pacing_wait_us": self.pacing_wait_us
            })
        );
    }
}

/// Only the TLS acceptor inserts this extension, after verifying the pinned
/// client certificate and handshake signature. No deserialization from headers.
#[derive(Clone)]
pub struct VerifiedClient {
    fingerprint: [u8; 32],
    validity: (i64, i64),
}
impl VerifiedClient {
    pub fn matches(&self, pin: &[u8; 32]) -> bool {
        let Ok(now) = i64::try_from(rustls::pki_types::UnixTime::now().as_secs()) else {
            return false;
        };
        &self.fingerprint == pin && (self.validity.0..=self.validity.1).contains(&now)
    }
    fn checked(leaf: &CertificateDer<'_>) -> Option<Self> {
        use x509_parser::prelude::{FromDer, X509Certificate};
        let (_, cert) = X509Certificate::from_der(leaf.as_ref()).ok()?;
        Some(Self {
            fingerprint: Sha256::digest(leaf.as_ref()).into(),
            validity: (
                cert.validity().not_before.timestamp(),
                cert.validity().not_after.timestamp(),
            ),
        })
    }
}
impl LocalServer {
    /// Bind one pre-enrolled client certificate to one restricted listener.
    pub fn new_mutual(
        listener: TcpListener,
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        limits: Limits,
        source: Ipv4Addr,
        client_pin: [u8; 32],
    ) -> Result<Self, TransportError> {
        let ip = listener
            .local_addr()
            .map_err(|_| TransportError::schema())?
            .ip();
        let access = match ip {
            IpAddr::V4(ip) if ip.is_loopback() && source.is_loopback() => Access::Loopback,
            IpAddr::V4(ip) if ip.is_private() && source.is_private() && ip != source => {
                Access::Peers(vec![source])
            }
            _ => return Err(TransportError::schema()),
        };
        Self::build(listener, cert, key, limits, access, Some(client_pin))
    }
    pub fn new(
        listener: TcpListener,
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        limits: Limits,
    ) -> Result<Self, TransportError> {
        if !listener.local_addr().is_ok_and(|a| a.ip().is_loopback()) {
            return Err(TransportError::schema());
        }
        Self::build(listener, cert, key, limits, Access::Loopback, None)
    }

    /// Bind a product handler to one private LAN address and an explicit list
    /// of peer addresses. IP filtering is applied before TLS, independently of
    /// the certificate pin and the signed request or grant checked by the handler.
    pub fn new_private_lan(
        listener: TcpListener,
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        limits: Limits,
        sources: Vec<Ipv4Addr>,
    ) -> Result<Self, TransportError> {
        if !(1..=16).contains(&sources.len())
            || sources.iter().any(|ip| !ip.is_private())
            || !listener.local_addr().is_ok_and(|address| {
                matches!(address.ip(), IpAddr::V4(ip) if ip.is_private() && !sources.contains(&ip))
            })
        {
            return Err(TransportError::schema());
        }
        Self::build(listener, cert, key, limits, Access::Peers(sources), None)
    }

    /// The Coordinator authenticates device identity independently of source
    /// IP. Use only with the pinned HTTPS v2 Coordinator handler.
    pub fn new_private_coordinator(
        listener: TcpListener,
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        limits: Limits,
    ) -> Result<Self, TransportError> {
        if !listener
            .local_addr()
            .is_ok_and(|address| matches!(address.ip(), IpAddr::V4(ip) if ip.is_private()))
        {
            return Err(TransportError::schema());
        }
        Self::build(
            listener,
            cert,
            key,
            limits,
            Access::PrivateCoordinator,
            None,
        )
        .map(|server| server.with_traffic(TrafficController::automatic()))
    }

    fn build(
        listener: TcpListener,
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        limits: Limits,
        access: Access,
        pin: Option<[u8; 32]>,
    ) -> Result<Self, TransportError> {
        limits.validate()?;
        let certificate_digest = Sha256::digest(cert.as_ref()).into();
        let key_exchange = crate::tls::KeyExchange::configured()?;
        let config = ServerConfig::builder_with_provider(provider(key_exchange))
            .with_protocol_versions(key_exchange.versions())
            .map_err(|_| TransportError::local(Diagnostic::TlsError))?;
        let config = match pin {
            None => config.with_no_client_auth(),
            Some(pin) => config.with_client_cert_verifier(crate::tls::enrolled_client(
                pin,
                provider(key_exchange),
            )),
        };
        let config = config
            .with_single_cert(vec![cert], key)
            .map_err(|_| TransportError::local(Diagnostic::TlsError))?;
        Ok(Self {
            listener,
            acceptor: TlsAcceptor::from(Arc::new(config)),
            key_exchange,
            certificate_digest,
            header_timeout: limits.response,
            limits,
            access,
            traffic: None,
        })
    }

    pub fn with_traffic(mut self, traffic: TrafficController) -> Self {
        self.traffic = Some(traffic);
        self
    }

    pub fn traffic(&self) -> Option<&TrafficController> {
        self.traffic.as_ref()
    }

    pub fn certificate_digest(&self) -> [u8; 32] {
        self.certificate_digest
    }

    /// Shorten the HTTP/1 header deadline, which also covers idle keep-alive,
    /// independently of the time allowed for an authenticated handler.
    pub fn with_header_timeout(mut self, deadline: Duration) -> Result<Self, TransportError> {
        if deadline.is_zero() || deadline > self.limits.response {
            return Err(TransportError::schema());
        }
        self.header_timeout = deadline;
        Ok(self)
    }

    pub fn address(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
    pub async fn serve<F, Fut>(self, handler: F, stop: CancellationToken) -> io::Result<()>
    where
        F: Fn(Request<Bytes>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<Bytes>> + Send + 'static,
    {
        let body_limit = self.limits.body_bytes;
        self.serve_bounded(
            ServerCapacity {
                connections: 16,
                requests: 16,
                transfers: 8,
            },
            move |_, _| Ingress {
                body_limit,
                transfer: false,
                require_length: false,
                managed_upload: false,
            },
            handler,
            stop,
        )
        .await
    }

    pub async fn serve_bounded<F, Fut>(
        self,
        capacity: ServerCapacity,
        ingress: impl Fn(&Method, &Uri) -> Ingress + Send + Sync + 'static,
        handler: F,
        stop: CancellationToken,
    ) -> io::Result<()>
    where
        F: Fn(Request<Bytes>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<Bytes>> + Send + 'static,
    {
        if capacity.connections == 0
            || capacity.connections > 256
            || capacity.requests == 0
            || capacity.requests > capacity.connections
            || capacity.transfers == 0
            || capacity.transfers >= capacity.requests
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid HTTPS capacity",
            ));
        }
        let limits = self.limits;
        let header_timeout = self.header_timeout;
        let key_exchange = self.key_exchange;
        let profile = std::env::var_os("KVALAH_LAB_PROFILE_PHASES").is_some();
        let handler = Arc::new(handler);
        let ingress = Arc::new(ingress);
        let connections = Arc::new(Semaphore::new(capacity.connections));
        let slots = ServerSlots {
            profile,
            transfers: Arc::new(Semaphore::new(if self.traffic.is_some() {
                capacity.transfers.min(2)
            } else {
                capacity.transfers
            })),
            requests: Arc::new(Semaphore::new(capacity.requests)),
            traffic: self.traffic,
        };
        let mut jobs = JoinSet::new();
        loop {
            tokio::select! { biased;
                _=stop.cancelled()=>break,
                Some(_)=jobs.join_next(),if !jobs.is_empty()=>{},
                accept=self.listener.accept()=>{
                    let(socket,source)=accept?;
                    if !self.access.allows(source.ip()) {continue;}
                    let Ok(permit)=connections.clone().try_acquire_owned() else {continue;};
                    let automatic = slots.traffic.as_ref().is_some_and(TrafficController::is_automatic);
                    let socket_ref = socket2::SockRef::from(&socket);
                    if automatic && socket_ref.set_send_buffer_size(8 * 1024).is_err() {
                        continue;
                    }
                    if profile {
                        eprintln!("{}", serde_json::json!({"server_socket": true,
                            "automatic": automatic, "requested_send_buffer": automatic.then_some(8192),
                            "send_buffer_bytes": socket_ref.send_buffer_size().ok()}));
                    }
                    socket.set_nodelay(true)?;let handler=handler.clone();let tls=self.acceptor.clone();let lim=limits.clone();
                    let slots=slots.clone();let ingress=ingress.clone();let stop=stop.clone();
                    jobs.spawn(async move {
                        let _permit=permit;
                        let start = Instant::now();
                        let Ok(Ok(stream))=timeout(lim.handshake,tls.accept(socket)).await else{return;};
                        if key_exchange.check(stream.get_ref().1,"server",start.elapsed()).is_err() { return; }
                        let client=stream.get_ref().1.peer_certificates().and_then(|c|c.first()).and_then(VerifiedClient::checked);
                        let last_request = profile.then(|| Arc::new(Mutex::new(None)));
                        let trace = last_request.clone();
                        let mut options=http1::Builder::new();
                        let timer = HeaderTimer {
                            ordinary: header_timeout,
                            after_data: Arc::new(AtomicBool::new(false)),
                        };
                        let data_grace = timer.after_data.clone();
                        options.max_headers(lim.max_headers).max_buf_size(lim.header_bytes).timer(timer.clone()).header_read_timeout(header_timeout);
                        let svc=service_fn(move|mut req:Request<hyper::body::Incoming>| {
                            if let Some(peer)=&client { req.extensions_mut().insert(peer.clone()); }
                            let handler=handler.clone();let limits=lim.clone();let slots=slots.clone();
                            let data_grace = data_grace.clone();
                            data_grace.store(false, Ordering::Relaxed);
                            let policy=ingress(req.method(),req.uri());
                            if let Some(trace) = &trace {
                                *trace.lock().expect("connection diagnostics") = Some((policy.transfer, Instant::now()));
                            }
                            async move {
                                let data_download = policy.transfer && req.method() == Method::GET;
                                let reply=read_request(req,policy,limits,slots,&*handler).await;
                                // TLS, a response-producing Data request and
                                // the same connection are required for grace.
                                if data_download && reply.status().is_success()
                                    && reply.headers().get(header::CONTENT_LENGTH).and_then(|n| n.to_str().ok())
                                        .and_then(|n| n.parse::<usize>().ok()).is_some_and(|n| n >= 512 << 10)
                                {
                                    data_grace.store(true, Ordering::Relaxed);
                                }
                                Ok::<_,std::convert::Infallible>(reply)
                            }
                        });
                        let connection=options.serve_connection(TokioIo::new(stream),svc);
                        tokio::pin!(connection);
                        tokio::select! {
                            result=&mut connection=>{
                                if let Some(trace) = &last_request {
                                    let last = *trace.lock().expect("connection diagnostics");
                                    let reason = match &result {
                                        Ok(()) => "closed",
                                        Err(error) if error.is_timeout() => "header_read_timeout",
                                        Err(error) if error.is_incomplete_message() => "incomplete_message",
                                        Err(_) => "http_error",
                                    };
                                    eprintln!("{}", serde_json::json!({
                                        "server_connection_end":reason,
                                        "data":last.map(|(data, _)| data),
                                        "since_request_ms":last.map(|(_, at)| at.elapsed().as_secs_f64()*1000.0),
                                        "header_read_timeout_ms":timer.budget().as_millis() as u64,
                                        "error":result.err().map(|error| error.to_string()),
                                    }));
                                }
                            },
                            _=stop.cancelled()=>{
                                connection.as_mut().graceful_shutdown();
                                let _=timeout(Duration::from_secs(2),connection).await;
                            }
                        }
                    });
                }
            }
        }
        let _ = timeout(Duration::from_secs(3), async {
            while jobs.join_next().await.is_some() {}
        })
        .await;
        jobs.shutdown().await;
        Ok(())
    }
}

async fn read_request<F, Fut>(
    req: Request<hyper::body::Incoming>,
    policy: Ingress,
    limits: Limits,
    slots: ServerSlots,
    handler: &F,
) -> Response<HttpBody>
where
    F: Fn(Request<Bytes>) -> Fut,
    Fut: Future<Output = Response<Bytes>>,
{
    let Ok(_request) = slots.requests.try_acquire() else {
        return problem(503, "UNAVAILABLE").map(full);
    };
    let transfer = if policy.transfer {
        let Ok(transfer) = slots.transfers.try_acquire_owned() else {
            return problem(503, "UNAVAILABLE").map(full);
        };
        Some(transfer)
    } else {
        None
    };
    let cap = policy.body_limit.min(limits.body_bytes);
    if policy.require_length && req.headers().contains_key(header::TRANSFER_ENCODING) {
        return problem(422, "INVALID_SCHEMA").map(full);
    }
    let length = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    if length.is_some_and(|n| n > cap) {
        return problem(413, "TOO_LARGE").map(full);
    }
    let body_budget = if policy.managed_upload
        && let Some(bytes) = length.filter(|n| (1..=crate::adaptive::MAX_PART_BYTES).contains(n))
    {
        limits
            .read
            .max(crate::traffic::upload_body_budget(bytes, true))
    } else {
        limits.read
    };
    let (parts, body) = req.into_parts();
    let upload_trace = (policy.managed_upload && slots.profile).then(|| {
        (
            parts
                .headers
                .get("x-kc-request-id")
                .and_then(|value| value.to_str().ok())
                .filter(|value| value.len() <= 64)
                .map(str::to_owned),
            Instant::now(),
        )
    });
    let mut received_body = 0_usize;
    let limited = Limited::new(body, cap).map_frame(|frame| {
        if upload_trace.is_some() {
            received_body += frame.data_ref().map_or(0, |data| data.len());
        }
        frame
    });
    let read = timeout(body_budget, limited.collect()).await;
    if let Some((id, started)) = &upload_trace {
        eprintln!(
            "{}",
            serde_json::json!({"event":"upload_body_read","id":id,
            "offered_payload_bytes":length,"received_application_bytes":received_body,
            "body_ms":started.elapsed().as_secs_f64()*1000.,
            "body_budget_ms":body_budget.as_millis(),
            "outcome":match &read {
                Ok(Ok(_))=>"complete",
                Ok(Err(_))=>"read_error",
                Err(_)=>"body_deadline",
            }}),
        );
    }
    let mut response_source = "body";
    let reply = match read {
        Ok(Ok(input)) => {
            let bytes = input.to_bytes();
            response_source = "handler";
            match timeout(limits.response, handler(Request::from_parts(parts, bytes))).await {
                Ok(r) if r.body().len() <= limits.body_bytes => r,
                Ok(_) => problem(413, "TOO_LARGE"),
                Err(_) => {
                    response_source = "handler_deadline";
                    problem(503, "UNAVAILABLE")
                }
            }
        }
        Ok(Err(error)) => request_body_problem(error.as_ref()),
        Err(_) => problem(408, "UNAVAILABLE"),
    };
    if let Some((id, started)) = upload_trace {
        eprintln!(
            "{}",
            serde_json::json!({"event":"upload_server_response","id":id,
                    "status":reply.status().as_u16(),"elapsed_ms":started.elapsed().as_secs_f64()*1000.,
                    "source":response_source})
        );
    }
    match transfer {
        Some(slot) => transfer_response(reply, slot, slots.traffic, slots.profile),
        None => reply.map(full),
    }
}

fn request_body_problem(error: &(dyn std::error::Error + 'static)) -> Response<Bytes> {
    if error.is::<LengthLimitError>() {
        problem(413, "TOO_LARGE")
    } else {
        problem(503, "UNAVAILABLE")
    }
}

fn transfer_response(
    reply: Response<Bytes>,
    permit: OwnedSemaphorePermit,
    traffic: Option<TrafficController>,
    profile: bool,
) -> Response<HttpBody> {
    let (mut head, bytes) = reply.into_parts();
    let authority = head.extensions.remove::<TransferAuthority>();
    let source = head
        .extensions
        .remove::<TransferSource>()
        .map_or_else(String::new, |source| source.0);
    head.headers
        .insert(header::CONTENT_LENGTH, bytes.len().into());
    // Keep the transfer slot while the socket drains a slow response. Yield
    // bounded frames so Hyper can apply backpressure instead of taking the
    // whole artifact part into a second write buffer at once.
    let activity = traffic
        .as_ref()
        .and_then(|pacer| pacer.track_body_for(&source));
    let trace = profile.then(|| BodyTrace {
        last_frame: None,
        consumer_wait_us: 0,
        pacing_wait_us: 0,
        frames: 0,
        released_bytes: 0,
    });
    let frames = futures_util::stream::try_unfold(
        (bytes, permit, traffic, authority, activity, source, trace),
        |(mut bytes, permit, traffic, authority, activity, source, mut trace)| async {
            if bytes.is_empty() {
                return Ok(None);
            }
            let size = bytes.len().min(
                traffic
                    .as_ref()
                    .map_or(32 * 1024, TrafficController::frame_bytes),
            );
            let pace = async {
                if let Some(pacer) = &traffic {
                    pacer.send_to(&source, size).await;
                }
            };
            let requested_at = trace.as_ref().map(|_| Instant::now());
            if let Some(permit) = &authority {
                tokio::select! {
                    biased;
                    _ = permit.cancel.cancelled() => return Err(io::ErrorKind::Interrupted.into()),
                    _ = tokio::time::sleep_until(permit.expires) => return Err(io::ErrorKind::TimedOut.into()),
                    _ = pace => {}
                }
            } else {
                pace.await;
            }
            let next = bytes.split_to(size);
            if let Some((trace, requested_at)) = trace.as_mut().zip(requested_at) {
                if let Some(previous) = trace.last_frame {
                    trace.consumer_wait_us += requested_at.duration_since(previous).as_micros();
                }
                let now = Instant::now();
                trace.pacing_wait_us += now.duration_since(requested_at).as_micros();
                trace.last_frame = Some(now);
                trace.frames += 1;
                trace.released_bytes += size;
            }
            Ok(Some((
                Frame::data(next),
                (bytes, permit, traffic, authority, activity, source, trace),
            )))
        },
    );
    Response::from_parts(head, StreamBody::new(frames).boxed_unsync())
}

fn problem(status: u16, code: &str) -> Response<Bytes> {
    static IDS: AtomicU64 = AtomicU64::new(0);
    let id = format!("transport-{:012x}", IDS.fetch_add(1, Ordering::Relaxed));
    let mut response = Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("cache-control", "no-store");
    if status == 503 {
        response = response.header(header::RETRY_AFTER, "2");
    }
    response
        .body(Bytes::from(
            serde_json::json!({"error":{"code":code,"message":code,"correlation_id":id}})
                .to_string(),
        ))
        .expect("fixed HTTP response")
}

#[cfg(test)]
mod body_tests {
    use super::*;

    #[tokio::test]
    async fn interrupted_body_is_retryable_and_the_size_limit_remains_terminal() {
        let interrupted = io::Error::new(io::ErrorKind::UnexpectedEof, "controlled half body");
        assert_eq!(request_body_problem(&interrupted).status(), 503);
        let oversized = Limited::new(http_body_util::Full::new(Bytes::from_static(b"abc")), 2)
            .collect()
            .await
            .unwrap_err();
        assert_eq!(request_body_problem(oversized.as_ref()).status(), 413);
    }
}
