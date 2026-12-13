use crate::{
    CancellationToken, Diagnostic, Phase, TransportError, response_error, tls::client_config,
    traffic::TrafficController,
};
use bytes::Bytes;
use futures_util::{FutureExt, TryStreamExt};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Request, Uri,
    body::Frame,
    client::conn::http1::{self, SendRequest},
    header::{CONTENT_LENGTH, HOST, TRANSFER_ENCODING},
};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpSocket, TcpStream, lookup_host},
    sync::{Semaphore, oneshot},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_rustls::TlsConnector;
use tokio_util::io::ReaderStream;

pub const PART_READ_LIMIT: Duration = Duration::from_secs(90);

pub(crate) type HttpBody = UnsyncBoxBody<Bytes, io::Error>;
// Apply one connect budget across name resolution and all returned addresses.
async fn connect_tcp<I>(
    resolution: impl Future<Output = io::Result<I>>,
    budget: Duration,
    local: Option<Ipv4Addr>,
) -> Result<TcpStream, TransportError>
where
    I: Iterator<Item = SocketAddr>,
{
    let attempt = async {
        let addresses = resolution
            .await
            .map_err(|_| TransportError::local(Diagnostic::DnsError))?;
        let mut failure = Diagnostic::DnsError;
        for address in addresses {
            let connection = match local {
                Some(ip) if matches!(address, SocketAddr::V4(v4) if v4.ip().is_private()) => {
                    let socket = TcpSocket::new_v4()
                        .map_err(|_| TransportError::local(Diagnostic::ConnectionReset))?;
                    socket
                        .bind(SocketAddr::from((ip, 0)))
                        .map_err(|_| TransportError::local(Diagnostic::ConnectionReset))?;
                    socket.connect(address).await
                }
                Some(_) => return Err(TransportError::schema()),
                None => TcpStream::connect(address).await,
            };
            match connection {
                Ok(stream) => return Ok(stream),
                Err(_) => failure = Diagnostic::ConnectionReset,
            }
        }
        Err(TransportError::local(failure))
    };
    timeout(budget, attempt)
        .await
        .map_err(|_| TransportError::local(Diagnostic::ConnectTimeout))?
}

pub(crate) fn full(bytes: Bytes) -> HttpBody {
    Full::new(bytes).map_err(|e| match e {}).boxed_unsync()
}

fn pace_body(
    body: HttpBody,
    pacer: TrafficController,
    completion: Option<(usize, oneshot::Sender<()>)>,
    trace: Option<Arc<UploadFrames>>,
) -> HttpBody {
    let activity = pacer.track_body();
    let frames = futures_util::stream::try_unfold(
        (
            body.into_data_stream(),
            pacer,
            Bytes::new(),
            completion,
            activity,
            trace,
            None::<Instant>,
        ),
        |(mut input, pacer, mut pending, mut completion, activity, trace, last_release)| async move {
            if let Some((trace, last)) = trace.as_ref().zip(last_release) {
                trace
                    .poll_gap_us
                    .fetch_add(last.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
            while pending.is_empty() {
                match input.try_next().await? {
                    Some(bytes) => pending = bytes,
                    None => return Ok(None),
                }
            }
            let bytes = pending.len().min(pacer.frame_bytes());
            let pacing_started = trace.as_ref().map(|_| Instant::now());
            pacer.send(bytes).await;
            let frame = Frame::data(pending.split_to(bytes));
            if let Some((trace, started)) = trace.as_ref().zip(pacing_started) {
                trace.released.fetch_add(bytes as u64, Ordering::Relaxed);
                trace
                    .pacing_us
                    .fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
            if let Some((remaining, _)) = completion.as_mut() {
                *remaining -= bytes.min(*remaining);
                if *remaining == 0
                    && let Some((_, done)) = completion.take()
                {
                    let _ = done.send(());
                }
            }
            let last_release = trace.as_ref().map(|_| Instant::now());
            Ok(Some((
                frame,
                (
                    input,
                    pacer,
                    pending,
                    completion,
                    activity,
                    trace,
                    last_release,
                ),
            )))
        },
    );
    StreamBody::new(frames).boxed_unsync()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Control,
    Data,
}
#[derive(Clone, Debug)]
pub struct Limits {
    pub connect: Duration,
    pub handshake: Duration,
    pub response: Duration,
    pub read: Duration,
    pub max_headers: usize,
    pub header_bytes: usize,
    pub body_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            handshake: Duration::from_secs(10),
            response: Duration::from_secs(15),
            read: Duration::from_secs(30),
            max_headers: 100,
            header_bytes: 16 * 1024,
            body_bytes: 16 * 1024 * 1024,
        }
    }
}
impl Limits {
    pub(crate) fn validate(&self) -> Result<(), TransportError> {
        if !(8192..=64 * 1024).contains(&self.header_bytes)
            || !(1..=128).contains(&self.max_headers)
            || self.body_bytes > 16 * 1024 * 1024
            || [self.connect, self.handshake, self.response, self.read]
                .iter()
                .any(|d| d.is_zero() || *d > Duration::from_secs(600))
        {
            return Err(TransportError::schema());
        }
        Ok(())
    }
}
/// Streamed sources require a known content length, as for signed Node HTTPS v2.
pub struct RequestBody {
    bytes: usize,
    body: HttpBody,
}
impl RequestBody {
    pub fn bytes(bytes: impl Into<Bytes>) -> Self {
        let bytes = bytes.into();
        Self {
            bytes: bytes.len(),
            body: full(bytes),
        }
    }
    pub fn reader(reader: impl AsyncRead + Send + Unpin + 'static, len: usize) -> Self {
        let stream = ReaderStream::new(reader.take(len as u64)).map_ok(Frame::data);
        Self {
            bytes: len,
            body: StreamBody::new(stream).boxed_unsync(),
        }
    }
}
impl Default for RequestBody {
    fn default() -> Self {
        Self::bytes(Bytes::new())
    }
}
pub struct Reply {
    pub status: u16,
    pub headers: hyper::HeaderMap,
    pub bytes: usize,
    pub reused: bool,
    pub correlation_id: String,
    pub timings: Timings,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Timings {
    pub connect: Option<Duration>,
    pub tls: Option<Duration>,
    pub headers: Duration,
    pub body: Duration,
    pub upload_body: Option<Duration>,
    pub upload_confirmation: Option<Duration>,
}

#[derive(Default)]
struct UploadFrames {
    released: AtomicU64,
    pacing_us: AtomicU64,
    poll_gap_us: AtomicU64,
}

#[derive(Default)]
struct ExchangeTrace {
    exposed: Option<Arc<UploadFrames>>,
    timing: Timings,
    body_budget: Option<Duration>,
    confirmation_budget: Option<Duration>,
    reused: Option<bool>,
    admission: Option<Duration>,
}

struct ReadLimits {
    bytes: usize,
    absolute: Duration,
    progress: Duration,
    managed_upload: bool,
}
struct Socket {
    send: SendRequest<HttpBody>,
    driver: JoinHandle<()>,
}
impl Drop for Socket {
    fn drop(&mut self) {
        self.driver.abort();
    }
}
struct Pool {
    limits: Semaphore,
    idle: Mutex<Vec<Socket>>,
    idle_limit: usize,
}
impl Pool {
    fn new(concurrency: usize, idle_limit: usize) -> Self {
        Self {
            limits: Semaphore::new(concurrency),
            idle: Mutex::new(Vec::new()),
            idle_limit,
        }
    }
}
pub struct Client {
    host: String,
    authority: String,
    port: u16,
    connector: TlsConnector,
    mutual: bool,
    key_exchange: crate::tls::KeyExchange,
    limits: Limits,
    control: Pool,
    data: Pool,
    closed: CancellationToken,
    traffic: Option<TrafficController>,
    local: Option<Ipv4Addr>,
    received: AtomicU64,
    reading_data_bodies: AtomicU64,
}

struct ReadingDataBody<'a>(&'a AtomicU64);

impl Drop for ReadingDataBody<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
impl Client {
    pub fn new(endpoint: &str, pin: &str, limits: Limits) -> Result<Arc<Self>, TransportError> {
        Self::new_with_traffic(endpoint, pin, limits, None)
    }

    pub fn new_with_traffic(
        endpoint: &str,
        pin: &str,
        limits: Limits,
        traffic: Option<TrafficController>,
    ) -> Result<Arc<Self>, TransportError> {
        Self::configured(endpoint, pin, limits, traffic, None, None)
    }

    /// Select the source address of this socket only. No route or interface
    /// configuration is changed. Require literal private IPv4 at both ends.
    pub fn new_private_lan(
        endpoint: &str,
        pin: &str,
        limits: Limits,
        source: Ipv4Addr,
    ) -> Result<Arc<Self>, TransportError> {
        Self::configured(endpoint, pin, limits, None, Some(source), None)
    }

    /// A separate client and pool for this local leaf and enrolled server pin.
    pub fn new_mutual(
        endpoint: &str,
        pin: &str,
        limits: Limits,
        local: Option<Ipv4Addr>,
        cert: rustls::pki_types::CertificateDer<'static>,
        key: rustls::pki_types::PrivateKeyDer<'static>,
    ) -> Result<Arc<Self>, TransportError> {
        Self::configured(endpoint, pin, limits, None, local, Some((cert, key)))
    }
    pub fn uses_client_identity(&self) -> bool {
        self.mutual
    }
    fn configured(
        endpoint: &str,
        pin: &str,
        limits: Limits,
        traffic: Option<TrafficController>,
        local: Option<Ipv4Addr>,
        identity: Option<(
            rustls::pki_types::CertificateDer<'static>,
            rustls::pki_types::PrivateKeyDer<'static>,
        )>,
    ) -> Result<Arc<Self>, TransportError> {
        limits.validate()?;
        let url = url::Url::parse(endpoint).map_err(|_| TransportError::schema())?;
        if url.scheme() != "https"
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some() || local.is_some_and(|ip| {
            !ip.is_private()
                || !matches!(url.host(),Some(url::Host::Ipv4(v4)) if v4.is_private() && v4 != ip)
        }) {
            return Err(TransportError::schema());
        }
        let authority = url[url::Position::BeforeHost..url::Position::AfterPort].to_string();
        let host = url
            .host_str()
            .ok_or_else(TransportError::schema)?
            .trim_matches(['[', ']'])
            .to_string();
        let key_exchange = crate::tls::KeyExchange::configured()?;
        Ok(Arc::new(Self {
            host,
            authority,
            port: url
                .port_or_known_default()
                .ok_or_else(TransportError::schema)?,
            mutual: identity.is_some(),
            connector: TlsConnector::from(client_config(pin, key_exchange, identity)?),
            key_exchange,
            limits,
            control: Pool::new(4, 2),
            data: Pool::new(1, 1),
            closed: CancellationToken::new(),
            traffic,
            local,
            received: AtomicU64::new(0),
            reading_data_bodies: AtomicU64::new(0),
        }))
    }
    pub fn close(&self) {
        self.closed.cancel();
        self.reset_path();
    }

    pub fn reset_path(&self) {
        self.control.idle.lock().expect("control pool").clear();
        self.data.idle.lock().expect("data pool").clear();
        if let Some(traffic) = &self.traffic {
            traffic.reset();
        }
    }

    pub fn receive_progress(&self) -> (bool, u64) {
        (
            self.data.limits.available_permits() == 0,
            self.received.load(Ordering::Relaxed),
        )
    }

    pub fn receive_body_progress(&self) -> (bool, u64) {
        (
            self.reading_data_bodies.load(Ordering::Relaxed) != 0,
            self.received.load(Ordering::Relaxed),
        )
    }

    pub fn automatic_pacing(&self) -> bool {
        self.traffic
            .as_ref()
            .is_some_and(TrafficController::is_automatic)
    }

    pub fn managed_upload_part_width(&self) -> Option<u64> {
        self.traffic
            .as_ref()
            .map(TrafficController::managed_part_width)
    }

    pub fn minimum_upload_duration(&self, bytes: usize) -> Duration {
        self.traffic
            .as_ref()
            .map_or(Duration::ZERO, |pacer| pacer.minimum_send_time(bytes))
    }

    pub fn check_upload_window(
        &self,
        bytes: usize,
        managed: bool,
        remaining: Duration,
    ) -> Result<(), TransportError> {
        let body_window = if managed {
            self.limits
                .read
                .max(crate::traffic::upload_body_budget(bytes, true))
        } else {
            self.limits.read
        };
        if remaining.is_zero() || self.minimum_upload_duration(bytes) >= body_window.min(remaining)
        {
            return Err(TransportError::new(
                Diagnostic::Limit,
                "RESOURCE_POLICY_BLOCKED",
            ));
        }
        Ok(())
    }

    async fn connect(
        &self,
        timings: &mut Timings,
        channel: Channel,
    ) -> Result<Socket, TransportError> {
        let start = Instant::now();
        let stream = connect_tcp(
            lookup_host((self.host.as_str(), self.port)),
            self.limits.connect,
            self.local,
        )
        .await
        .map_err(|error| error.during(Phase::Connect))?;
        timings.connect = Some(start.elapsed());
        if channel == Channel::Data
            && self
                .traffic
                .as_ref()
                .is_some_and(TrafficController::is_automatic)
        {
            socket2::SockRef::from(&stream)
                .set_send_buffer_size(8 * 1024)
                .map_err(|_| {
                    TransportError::local(Diagnostic::ConnectionReset).during(Phase::Connect)
                })?;
        }
        if std::env::var_os("KVALAH_LAB_PROFILE_PHASES").is_some() {
            eprintln!(
                "{}",
                serde_json::json!({"client_socket": true, "data": channel == Channel::Data,
                "automatic": self.automatic_pacing(),
                "send_buffer_bytes": socket2::SockRef::from(&stream).send_buffer_size().ok()})
            );
        }
        stream
            .set_nodelay(true)
            .map_err(|_| TransportError::local(Diagnostic::ConnectionReset))?;
        let name = ServerName::try_from(self.host.clone()).map_err(|_| TransportError::schema())?;
        let start = Instant::now();
        let stream=timeout(self.limits.handshake,self.connector.connect(name,stream)).await
            .map_err(|_|TransportError::local(Diagnostic::TlsError).during(Phase::Tls))?.map_err(|err| {
                // Downcast to our own typed rustls failure; no parsing of OS-localised messages.
                let pin=err.get_ref().and_then(|e|e.downcast_ref::<rustls::Error>())
                    .is_some_and(|e|matches!(e,rustls::Error::General(reason) if reason=="kvalah:pin_mismatch"));
                TransportError::local(if pin {Diagnostic::PinMismatch} else {Diagnostic::TlsError}).during(Phase::Tls)
            })?;
        timings.tls = Some(start.elapsed());
        self.key_exchange
            .check(stream.get_ref().1, "client", start.elapsed())?;
        let mut options = http1::Builder::new();
        options
            .max_headers(self.limits.max_headers)
            .max_buf_size(self.limits.header_bytes);
        let (send, conn) = options
            .handshake(TokioIo::new(stream))
            .await
            .map_err(|_| TransportError::local(Diagnostic::ConnectionReset))?;
        Ok(Socket {
            send,
            driver: tokio::spawn(async move {
                let _ = conn.await;
            }),
        })
    }

    /// The response is consumed incrementally. Cancellation drops and closes the
    /// leased socket. No automatic replay occurs after an ambiguous upload/ACK.
    pub async fn request<W: AsyncWrite + Unpin>(
        &self,
        channel: Channel,
        req: Request<RequestBody>,
        output: &mut W,
        cancel: &CancellationToken,
    ) -> Result<Reply, TransportError> {
        self.request_bounded(
            channel,
            req,
            output,
            cancel,
            ReadLimits {
                bytes: self.limits.body_bytes,
                absolute: self.limits.read,
                progress: self.limits.read,
                managed_upload: false,
            },
        )
        .await
    }

    /// Send a registered Fusion result part within a bounded pacing window.
    /// Ownership, the round deadline and replay are checked by the caller.
    pub async fn request_managed_upload<W: AsyncWrite + Unpin>(
        &self,
        req: Request<RequestBody>,
        output: &mut W,
        cancel: &CancellationToken,
    ) -> Result<Reply, TransportError> {
        if req.method() != hyper::Method::PUT
            || !(1..=self.limits.body_bytes.min(crate::adaptive::MAX_PART_BYTES))
                .contains(&req.body().bytes)
        {
            return Err(TransportError::schema());
        }
        self.check_upload_window(req.body().bytes, true, Duration::MAX)?;
        self.request_bounded(
            Channel::Data,
            req,
            output,
            cancel,
            ReadLimits {
                bytes: self.limits.body_bytes,
                absolute: self.limits.read,
                progress: self.limits.read,
                managed_upload: true,
            },
        )
        .await
    }

    pub async fn request_part<W: AsyncWrite + Unpin>(
        &self,
        req: Request<RequestBody>,
        output: &mut W,
        cancel: &CancellationToken,
        bytes: usize,
        read: Duration,
    ) -> Result<Reply, TransportError> {
        if req.method() != hyper::Method::GET
            || req.body().bytes != 0
            || !(1..=self.limits.body_bytes.min(crate::adaptive::MAX_PART_BYTES)).contains(&bytes)
            || read.is_zero()
            || read > PART_READ_LIMIT
        {
            return Err(TransportError::schema());
        }
        self.request_bounded(
            Channel::Data,
            req,
            output,
            cancel,
            ReadLimits {
                bytes,
                absolute: PART_READ_LIMIT,
                progress: read,
                managed_upload: false,
            },
        )
        .await
    }

    async fn request_bounded<W: AsyncWrite + Unpin>(
        &self,
        channel: Channel,
        mut req: Request<RequestBody>,
        output: &mut W,
        cancel: &CancellationToken,
        read: ReadLimits,
    ) -> Result<Reply, TransportError> {
        let id = match req.headers().get("x-kc-request-id") {
            Some(header) => header
                .to_str()
                .ok()
                .filter(|s| !s.is_empty() && s.len() <= 128)
                .ok_or_else(TransportError::schema)?
                .to_owned(),
            None => {
                let id = correlation_id()?;
                if read.managed_upload
                    || req.method() == hyper::Method::POST && req.uri().path().ends_with("/renew")
                {
                    req.headers_mut().insert(
                        "x-kc-request-id",
                        id.parse().map_err(|_| TransportError::schema())?,
                    );
                }
                id
            }
        };
        let started = Instant::now();
        let profile =
            read.managed_upload && std::env::var_os("KVALAH_LAB_PROFILE_PHASES").is_some();
        let offered = req.body().bytes;
        let mut trace = ExchangeTrace {
            exposed: profile.then(|| Arc::new(UploadFrames::default())),
            ..ExchangeTrace::default()
        };
        let result = tokio::select! {biased; _=self.closed.cancelled()=>Err(TransportError::local(Diagnostic::Cancelled)), _=cancel.cancelled()=>Err(TransportError::local(Diagnostic::Cancelled)),
        result=self.exchange(channel,req,output,&id,read,&mut trace)=>result};
        if channel == Channel::Control
            && result.is_ok()
            && let Some(pacer) = &self.traffic
        {
            pacer.observe_control(started.elapsed());
        }
        if let Some(frames) = trace.exposed {
            let timing = trace.timing;
            let ms = |v: Duration| v.as_secs_f64() * 1000.;
            eprintln!(
                "{}",
                serde_json::json!({
                    "event":"upload_transport","id":id,"total_ms":ms(started.elapsed()),
                    "status":result.as_ref().ok().map(|reply| reply.status).or_else(||result.as_ref().err().and_then(|e|e.http_status)),
                    "reused":trace.reused,
                    "admission_ms":trace.admission.map(ms),
                    "pacing_mode":self.traffic.as_ref().map(|p| format!("{:?}",p.mode())),
                    "pacing_rate_bytes_s":self.traffic.as_ref().map(TrafficController::rate_bytes_s),
                    "offered_payload_bytes":offered,"released_application_bytes":frames.released.load(Ordering::Relaxed),
                    "progress_source":"hyper_frame_release",
                    "pacing_wait_us":frames.pacing_us.load(Ordering::Relaxed),
                    "application_poll_gap_us":frames.poll_gap_us.load(Ordering::Relaxed),
                    "connect_ms":timing.connect.map(ms),"tls_ms":timing.tls.map(ms),
                    "application_release_ms":timing.upload_body.map(ms),
                    "unconfirmed_delivery_ms":timing.upload_confirmation.map(ms),
                    "body_budget_ms":trace.body_budget.map(ms),
                    "confirmation_budget_ms":trace.confirmation_budget.map(ms),
                    "response_body_ms":ms(timing.body),
                    "code":result.as_ref().err().map(|error| &error.code),
                    "diagnostic":result.as_ref().err().map(|error| format!("{:?}",error.category)),
                    "phase":result.as_ref().err().and_then(|error| error.phase).map(|phase| format!("{phase:?}")),
                })
            );
        }
        result.map_err(|mut e| {
            e.correlation_id.get_or_insert(id);
            e.channel = Some(channel);
            e
        })
    }

    async fn exchange<W: AsyncWrite + Unpin>(
        &self,
        channel: Channel,
        req: Request<RequestBody>,
        output: &mut W,
        id: &str,
        read: ReadLimits,
        trace: &mut ExchangeTrace,
    ) -> Result<Reply, TransportError> {
        let pool = match channel {
            Channel::Control => &self.control,
            Channel::Data => &self.data,
        };
        let admission = Instant::now();
        let permit = pool.limits.try_acquire();
        trace.admission = Some(admission.elapsed());
        let _permit = permit.map_err(|_| TransportError::local(Diagnostic::QueueFull))?;
        let (parts, body) = req.into_parts();
        let uri: &Uri = &parts.uri;
        if uri.scheme().is_some()
            || uri.authority().is_some()
            || !uri.path().starts_with('/')
            || uri.path().starts_with("//")
            || [HOST, CONTENT_LENGTH, TRANSFER_ENCODING]
                .iter()
                .any(|key| parts.headers.contains_key(key))
        {
            return Err(TransportError::schema());
        }
        if body.bytes > self.limits.body_bytes || uri.to_string().len() > self.limits.header_bytes {
            return Err(TransportError::local(Diagnostic::Limit));
        }
        let upload = self
            .traffic
            .as_ref()
            .filter(|_| channel == Channel::Data && body.bytes > 0);
        let (released, completion) =
            if upload.is_some_and(|pacer| read.managed_upload || pacer.is_automatic()) {
                let (sender, receiver) = oneshot::channel();
                (Some(receiver), Some((body.bytes, sender)))
            } else {
                (None, None)
            };
        let mut req = Request::from_parts(
            parts,
            match upload {
                Some(pacer) => {
                    pace_body(body.body, pacer.clone(), completion, trace.exposed.clone())
                }
                None => body.body,
            },
        );
        let hdr = req.headers_mut();
        hdr.insert(
            HOST,
            self.authority
                .parse()
                .map_err(|_| TransportError::schema())?,
        );
        hdr.insert(CONTENT_LENGTH, body.bytes.into());
        if hdr.len() > self.limits.max_headers
            || hdr
                .iter()
                .map(|(n, v)| n.as_str().len() + v.as_bytes().len() + 4)
                .sum::<usize>()
                > self.limits.header_bytes
        {
            return Err(TransportError::local(Diagnostic::Limit));
        }
        let reused_socket = pool
            .idle
            .lock()
            .expect("idle pool")
            .pop()
            .filter(|s| !s.send.is_closed());
        let reused = reused_socket.is_some();
        trace.reused = Some(reused);
        let mut socket = match reused_socket {
            Some(sock) => sock,
            None => self.connect(&mut trace.timing, channel).await?,
        };
        let started = Instant::now();
        let headers_budget = if upload.is_some() {
            self.limits.response + self.limits.read
        } else {
            self.limits.response
        };
        let response = match released {
            Some(released) => {
                let budget = crate::traffic::upload_body_budget(body.bytes, read.managed_upload);
                self.automatic_upload_headers(&mut socket.send, req, released, budget, trace)
                    .await
            }
            None => timeout(headers_budget, async {
                socket.send.ready().await?;
                socket.send.send_request(req).await
            })
            .await
            .map_err(|_| TransportError::local(Diagnostic::ResponseTimeout).during(Phase::Headers))
            .and_then(|result| {
                result.map_err(|_| {
                    TransportError::local(Diagnostic::ConnectionReset).during(Phase::Headers)
                })
            }),
        };
        trace.timing.headers = started.elapsed();
        let response = response?;
        let (meta, mut incoming) = response.into_parts();
        let status = meta.status.as_u16();
        let limit = if status >= 300 {
            self.limits.body_bytes.min(64 * 1024)
        } else {
            read.bytes
        };
        if meta
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
            .is_some_and(|n| n > limit as u64)
        {
            return Err(TransportError::local(Diagnostic::Limit));
        }
        let mut seen = 0usize;
        let mut problem = Vec::new();
        let started = Instant::now();
        let drain = async {
            let _reading =
                (status < 300 && channel == Channel::Data && body.bytes == 0).then(|| {
                    self.reading_data_bodies.fetch_add(1, Ordering::Relaxed);
                    ReadingDataBody(&self.reading_data_bodies)
                });
            let has_progress_budget = read.progress < read.absolute;
            let mut progress = Instant::now();
            let mut advanced = false;
            loop {
                let next = if has_progress_budget {
                    let mut next = std::pin::pin!(incoming.frame());
                    match next.as_mut().now_or_never() {
                        Some(frame) => frame,
                        None => {
                            if advanced {
                                progress = Instant::now();
                                advanced = false;
                            }
                            tokio::time::timeout_at(progress + read.progress, next)
                                .await
                                .map_err(|_| {
                                    TransportError::local(Diagnostic::ResponseTimeout)
                                        .during(Phase::ReadProgress)
                                })?
                        }
                    }
                } else {
                    incoming.frame().await
                };
                let Some(next) = next else { break };
                let frame = next.map_err(|_| {
                    TransportError::local(Diagnostic::ConnectionReset).during(Phase::Body)
                })?;
                if let Ok(chunk) = frame.into_data() {
                    advanced |= !chunk.is_empty();
                    seen = seen
                        .checked_add(chunk.len())
                        .filter(|v| *v <= limit)
                        .ok_or_else(|| TransportError::local(Diagnostic::Limit))?;
                    if status >= 300 {
                        problem.extend_from_slice(&chunk);
                    } else {
                        output
                            .write_all(&chunk)
                            .await
                            .map_err(|_| TransportError::local(Diagnostic::ConnectionReset))?;
                        if channel == Channel::Data && body.bytes == 0 {
                            self.received
                                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                        }
                    }
                }
            }
            Ok::<(), TransportError>(())
        };
        let drained = timeout(read.absolute, drain).await;
        trace.timing.body = started.elapsed();
        drained.map_err(|_| {
            TransportError::local(Diagnostic::ResponseTimeout).during(Phase::Body)
        })??;
        if status < 300
            && let Some(traffic) = upload
        {
            traffic.observe_upload_ack(body.bytes as u64, trace.timing.headers);
        }
        {
            let mut idle = pool.idle.lock().expect("idle pool");
            if !self.closed.is_cancelled()
                && idle.len() < pool.idle_limit
                && !socket.send.is_closed()
            {
                idle.push(socket);
            }
        }
        if let Some(mut error) = response_error(status, &problem) {
            error.retry_after = meta
                .headers
                .get("retry-after")
                .and_then(|h| h.to_str().ok())
                .and_then(|v| {
                    v.parse::<u64>().ok().map(Duration::from_secs).or_else(|| {
                        httpdate::parse_http_date(v)
                            .ok()
                            .map(|t| t.duration_since(SystemTime::now()).unwrap_or_default())
                    })
                });
            return Err(error);
        }
        Ok(Reply {
            timings: trace.timing,
            status,
            headers: meta.headers,
            bytes: seen,
            reused,
            correlation_id: id.to_owned(),
        })
    }

    async fn automatic_upload_headers(
        &self,
        socket: &mut SendRequest<HttpBody>,
        request: Request<HttpBody>,
        released: oneshot::Receiver<()>,
        body_budget: Duration,
        trace: &mut ExchangeTrace,
    ) -> Result<hyper::Response<hyper::body::Incoming>, TransportError> {
        let header_timeout =
            || TransportError::local(Diagnostic::ResponseTimeout).during(Phase::Headers);
        let reset = || TransportError::local(Diagnostic::ConnectionReset).during(Phase::Headers);
        timeout(self.limits.response, socket.ready())
            .await
            .map_err(|_| header_timeout())?
            .map_err(|_| reset())?;
        wait_upload_confirmation(
            socket.send_request(request),
            released,
            body_budget,
            self.limits.response,
            trace,
        )
        .await
    }
}

async fn wait_upload_confirmation<T, E>(
    reply: impl Future<Output = Result<T, E>>,
    released: oneshot::Receiver<()>,
    body_budget: Duration,
    response_budget: Duration,
    trace: &mut ExchangeTrace,
) -> Result<T, TransportError> {
    tokio::pin!(reply);
    let body_started = Instant::now();
    trace.body_budget = Some(body_budget);
    let response = timeout(body_budget, async {
        tokio::select! {
            biased;
            reply = &mut reply => reply.map(Some).map_err(|_| {
                TransportError::local(Diagnostic::ConnectionReset).during(Phase::Headers)
            }),
            sent = released => sent.map(|_| None).map_err(|_| {
                TransportError::local(Diagnostic::ConnectionReset).during(Phase::Body)
            }),
        }
    })
    .await
    .map_err(|_| TransportError::local(Diagnostic::ResponseTimeout).during(Phase::Body))??;
    match response {
        Some(reply) => Ok(reply),
        None => {
            let confirmation_started = Instant::now();
            trace.timing.upload_body = Some(confirmation_started - body_started);
            // Hyper accepted the final frame. TLS/TCP and the receiver may
            // still be processing the request body. Keep the unused body
            // budget until the response or the original combined deadline.
            let deadline = body_started + body_budget + response_budget;
            trace.confirmation_budget =
                Some(deadline.saturating_duration_since(confirmation_started));
            let response = tokio::time::timeout_at(deadline, reply).await;
            trace.timing.upload_confirmation = Some(confirmation_started.elapsed());
            response
                .map_err(|_| {
                    TransportError::local(Diagnostic::ResponseTimeout)
                        .during(Phase::UploadConfirmation)
                })?
                .map_err(|_| {
                    TransportError::local(Diagnostic::ConnectionReset)
                        .during(Phase::UploadConfirmation)
                })
        }
    }
}

#[tokio::test(start_paused = true)]
async fn application_release_does_not_start_a_short_ack_timer() {
    let (last_frame, released) = oneshot::channel();
    last_frame.send(()).unwrap();
    let mut trace = ExchangeTrace::default();
    let received = async {
        // The receiver is still reading beyond the ordinary response window.
        tokio::time::sleep(Duration::from_secs(19)).await;
        Ok::<_, ()>(204)
    };
    let start = Instant::now();
    let result = wait_upload_confirmation(
        received,
        released,
        Duration::from_secs(30),
        Duration::from_secs(15),
        &mut trace,
    )
    .await
    .unwrap();
    assert_eq!(result, 204);
    assert_eq!(start.elapsed(), Duration::from_secs(19));
    assert!(trace.timing.upload_body.is_some());
    assert_eq!(
        trace.timing.upload_confirmation.unwrap(),
        Duration::from_secs(19)
    );
}

#[tokio::test(start_paused = true)]
async fn released_upload_stall_is_bounded_by_the_combined_window() {
    let (last_frame, released) = oneshot::channel();
    last_frame.send(()).unwrap();
    let mut trace = ExchangeTrace::default();
    let started = Instant::now();
    let error = wait_upload_confirmation(
        std::future::pending::<Result<(), ()>>(),
        released,
        Duration::from_secs(30),
        Duration::from_secs(15),
        &mut trace,
    )
    .await
    .unwrap_err();
    assert_eq!(started.elapsed(), Duration::from_secs(45));
    assert_eq!(error.category, Diagnostic::ResponseTimeout);
    assert_eq!(error.phase, Some(Phase::UploadConfirmation));
    assert_eq!(
        trace.timing.upload_confirmation.unwrap(),
        Duration::from_secs(45)
    );
}

/// Node accepts UUIDs on renew and otherwise assigns a new server-side log ID.
fn correlation_id() -> Result<String, TransportError> {
    let mut bytes = [0; 16];
    crate::tls::provider(crate::tls::KeyExchange::Preferred)
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| TransportError::local(Diagnostic::Unknown))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

#[cfg(test)]
mod connect_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn moving_body_obeys_its_absolute_limit_and_idle_has_its_own_diagnostic() {
        use hyper::{Response, server::conn::http1::Builder, service::service_fn};

        for (frames, gap, phase, seconds) in [
            (12, 7, None, 84),
            (13, 7, Some(Phase::Body), 90),
            (2, 9, Some(Phase::ReadProgress), 8),
        ] {
            let client = Client::new(
                "https://127.0.0.1:49100",
                &"11".repeat(32),
                Limits::default(),
            )
            .unwrap();
            let (left, right) = tokio::io::duplex(8192);
            let (send, connection) = http1::handshake(TokioIo::new(left)).await.unwrap();
            let driver = tokio::spawn(async move {
                let _ = connection.await;
            });
            client
                .data
                .idle
                .lock()
                .unwrap()
                .push(Socket { send, driver });
            let server = tokio::spawn(async move {
                let service = service_fn(|_| async move {
                    let body = futures_util::stream::unfold(frames, move |left| async move {
                        if left == 0 {
                            return None;
                        }
                        tokio::time::sleep(Duration::from_secs(gap)).await;
                        Some((
                            Ok::<_, io::Error>(Frame::data(Bytes::from_static(b"x"))),
                            left - 1,
                        ))
                    });
                    Ok::<_, io::Error>(Response::new(StreamBody::new(body).boxed_unsync()))
                });
                let _ = Builder::new()
                    .serve_connection(TokioIo::new(right), service)
                    .await;
            });
            let start = Instant::now();
            let mut output = Vec::new();
            let result = client
                .request_part(
                    Request::get("/part").body(RequestBody::default()).unwrap(),
                    &mut output,
                    &CancellationToken::new(),
                    frames,
                    Duration::from_secs(8),
                )
                .await;
            assert_eq!(start.elapsed(), Duration::from_secs(seconds));
            if let Some(phase) = phase {
                let error = result.err().expect("expected the body to time out");
                assert_eq!(error.category, Diagnostic::ResponseTimeout);
                assert_eq!(error.phase, Some(phase));
                assert!(output.len() < frames);
            } else {
                assert_eq!(result.unwrap().bytes, frames);
            }
            server.abort();
            client.close();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn legacy_fusion_part_fits_the_bounded_upload_window_at_the_automatic_floor() {
        use crate::traffic::{Pacing, upload_body_budget};

        let bytes = crate::adaptive::MAX_PART_BYTES;
        let layout_part = Bytes::from(vec![42; bytes]);
        let transmit = || async {
            let bps = (56_000_u64 * 100).div_ceil(82) * 8;
            let pacer = TrafficController::new(bps, Pacing::Fixed).unwrap();
            assert_eq!(pacer.rate_bytes_s(), 56_000);
            pace_body(full(layout_part.clone()), pacer, None, None)
                .collect()
                .await
                .unwrap()
                .to_bytes()
        };
        let ordinary = upload_body_budget(bytes, false);
        assert_eq!(ordinary, Duration::from_secs(60));
        assert!(timeout(ordinary, transmit()).await.is_err());

        let start = Instant::now();
        let budget = upload_body_budget(bytes, true);
        assert_eq!(budget, Duration::from_secs(83));
        let received = timeout(budget, transmit()).await.unwrap();
        assert!(start.elapsed() > ordinary);
        assert_eq!(received, layout_part);
        assert_eq!(upload_body_budget(512 << 10, true), Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_lower_bound_selects_a_bounded_part_and_declines_an_impossible_legacy_one() {
        use crate::traffic::Pacing;
        let pacer = TrafficController::new(64_000, Pacing::Adaptive).unwrap();
        let width = pacer.managed_part_width() as usize;
        assert_eq!(width, 16 << 10);
        let legacy = crate::adaptive::MAX_PART_BYTES;
        assert_eq!(
            pacer.minimum_send_time(legacy),
            Duration::from_millis(639_376)
        );
        let c = Client::new_with_traffic(
            "https://127.0.0.1",
            &"00".repeat(32),
            Limits::default(),
            Some(pacer.clone()),
        )
        .unwrap();
        assert_eq!(
            c.check_upload_window(legacy, true, Duration::from_secs(180))
                .unwrap_err()
                .code,
            "RESOURCE_POLICY_BLOCKED"
        );
        assert!(
            c.check_upload_window(width, true, Duration::from_secs(1))
                .is_err()
        );
        assert!(
            c.check_upload_window(width, true, Duration::from_secs(15))
                .is_ok()
        );
        let source = Bytes::from(vec![42; width]);
        let actual = timeout(
            Duration::from_secs(30),
            pace_body(full(source.clone()), pacer, None, None).collect(),
        )
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
        assert_eq!(actual, source);
    }

    #[tokio::test]
    async fn resolve_failure_and_connect_deadline_preserve_wire_error() {
        type Answers = io::Result<std::vec::IntoIter<std::net::SocketAddr>>;
        let budget = Duration::from_millis(10);
        let failed: Answers = Err(io::ErrorKind::NotFound.into());
        let dns = connect_tcp(std::future::ready(failed), budget, None)
            .await
            .unwrap_err();
        let stalled = connect_tcp(std::future::pending::<Answers>(), budget, None)
            .await
            .unwrap_err();
        assert_eq!(
            (dns.category, dns.code.as_str()),
            (Diagnostic::DnsError, "UNAVAILABLE")
        );
        assert_eq!(
            (stalled.category, stalled.code.as_str()),
            (Diagnostic::ConnectTimeout, "UNAVAILABLE")
        );
    }
}
