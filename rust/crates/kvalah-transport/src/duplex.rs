//! Single-use, mutually pinned, synchronous worker-pull connection.
//! Nothing here discovers peers or accepts addresses from a frame.
use crate::tls::{self, KeyExchange};
use rustls::{
    ClientConnection, ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName},
};
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

mod dial;

fn invalid<T>(_: T) -> io::Error {
    io::Error::other("pair handshake rejected")
}
type Bytes = Arc<AtomicU64>;

/// Finite authority reservation for measured TLS record bytes in both directions.
/// The holder can inspect a partial charge even if opening the pair fails.
pub struct WireQuota {
    remaining: AtomicU64,
    rx: AtomicU64,
    tx: AtomicU64,
}

impl WireQuota {
    pub fn new(limit: u64) -> io::Result<Arc<Self>> {
        if limit == 0 {
            return Err(quota_exhausted());
        }
        Ok(Arc::new(Self {
            remaining: AtomicU64::new(limit),
            rx: AtomicU64::new(0),
            tx: AtomicU64::new(0),
        }))
    }

    pub fn traffic(&self) -> (u64, u64) {
        (
            self.rx.load(Ordering::Acquire),
            self.tx.load(Ordering::Acquire),
        )
    }

    /// Meter one read by a fixed-peer ciphertext relay.
    pub fn read_wire(&self, stream: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
        let granted = self.reserve(buffer.len())?;
        let n = stream.read(&mut buffer[..granted]);
        self.finish(granted, n.as_ref().copied().unwrap_or(0), true);
        n
    }

    /// Meter one write by a fixed-peer ciphertext relay.
    pub fn write_wire(&self, stream: &mut impl Write, buffer: &[u8]) -> io::Result<usize> {
        let granted = self.reserve(buffer.len())?;
        let n = stream.write(&buffer[..granted]);
        self.finish(granted, n.as_ref().copied().unwrap_or(0), false);
        n
    }

    fn reserve(&self, requested: usize) -> io::Result<usize> {
        if requested == 0 {
            return Ok(0);
        }
        let requested = requested as u64;
        let mut available = self.remaining.load(Ordering::Acquire);
        loop {
            let grant = available.min(requested);
            if grant == 0 {
                return Err(quota_exhausted());
            }
            match self.remaining.compare_exchange_weak(
                available,
                available - grant,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(grant as usize),
                Err(observed) => available = observed,
            }
        }
    }

    fn finish(&self, requested: usize, actual: usize, read: bool) {
        let total = if read { &self.rx } else { &self.tx };
        total.fetch_add(actual as u64, Ordering::Release);
        self.remaining
            .fetch_add((requested - actual) as u64, Ordering::Release);
    }
}

fn quota_exhausted() -> io::Error {
    io::Error::other("TLS wire byte quota exhausted")
}

struct Admission<'a> {
    guard: Option<&'a mut dyn FnMut() -> io::Result<()>>,
    quota: Option<Arc<WireQuota>>,
}

struct Meter<S> {
    socket: S,
    rx: Bytes,
    tx: Bytes,
    quota: Option<Arc<WireQuota>>,
}
impl<S: Read> Read for Meter<S> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = match &self.quota {
            Some(quota) => quota.read_wire(&mut self.socket, b),
            None => self.socket.read(b),
        }?;
        self.rx.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}
impl<S: Write> Write for Meter<S> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = match &self.quota {
            Some(quota) => quota.write_wire(&mut self.socket, b),
            None => self.socket.write(b),
        }?;
        self.tx.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}
trait Duplex: Read + Write + Send {}
impl<T: Read + Write + Send> Duplex for T {}
pub struct Pair {
    stream: Box<dyn Duplex>,
    rx: Bytes,
    tx: Bytes,
    binding: [u8; 32],
}
impl Pair {
    pub fn binding(&self) -> [u8; 32] {
        self.binding
    }
    /// Counts TLS records on TCP, including handshake, excluding IP/TCP headers and retransmission.
    pub fn traffic(&self) -> (u64, u64) {
        (
            self.rx.load(Ordering::Relaxed),
            self.tx.load(Ordering::Relaxed),
        )
    }
    /// A coordinator binds exactly one private interface. A worker dials out.
    pub fn open(
        endpoint: SocketAddrV4,
        worker: Option<Ipv4Addr>,
        rendezvous: bool,
        certificate: Vec<u8>,
        key: Vec<u8>,
        pin: &str,
    ) -> io::Result<Self> {
        Self::connect(
            endpoint,
            worker,
            rendezvous,
            certificate,
            key,
            pin,
            Admission {
                guard: None,
                quota: None,
            },
        )
    }

    /// The caller owns the deadline and cancellation policy; TLS still pins both peers.
    /// Established I/O returns to the caller after a bounded socket wait.
    pub fn open_polled(
        endpoint: SocketAddrV4,
        worker: Option<Ipv4Addr>,
        rendezvous: bool,
        certificate: Vec<u8>,
        key: Vec<u8>,
        pin: &str,
        guard: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        Self::connect(
            endpoint,
            worker,
            rendezvous,
            certificate,
            key,
            pin,
            Admission {
                guard: Some(guard),
                quota: None,
            },
        )
    }

    pub fn open_bounded(
        endpoint: SocketAddrV4,
        worker: Option<Ipv4Addr>,
        rendezvous: bool,
        certificate: Vec<u8>,
        key: Vec<u8>,
        pin: &str,
        admission: (&mut dyn FnMut() -> io::Result<()>, Arc<WireQuota>),
    ) -> io::Result<Self> {
        let (guard, quota) = admission;
        Self::connect(
            endpoint,
            worker,
            rendezvous,
            certificate,
            key,
            pin,
            Admission {
                guard: Some(guard),
                quota: Some(quota),
            },
        )
    }

    /// Establish the same pinned client pair over a dedicated byte stream.
    /// The local supervisor owns the socket, deadline and cancellation of this
    /// stream. Only this process holds the TLS identity and sees application data.
    pub fn open_relayed(
        stream: impl Read + Write + Send + 'static,
        endpoint: SocketAddrV4,
        certificate: Vec<u8>,
        key: Vec<u8>,
        pin: &str,
        guard: &mut dyn FnMut() -> io::Result<()>,
        quota: Arc<WireQuota>,
    ) -> io::Result<Self> {
        guard()?;
        if !endpoint.ip().is_private() || endpoint.port() < 1024 {
            return Err(invalid(()));
        }
        let (rx, tx) = (Bytes::default(), Bytes::default());
        let mut meter = Meter {
            socket: stream,
            rx: rx.clone(),
            tx: tx.clone(),
            quota: Some(quota),
        };
        let cfg = client_tls(
            endpoint,
            CertificateDer::from(certificate),
            PrivateKeyDer::try_from(key).map_err(invalid)?,
            pin,
        )?;
        let (tls, binding) = finish_client_tls(cfg, &mut meter, Some(guard), Instant::now())?;
        Ok(Self {
            stream: Box::new(StreamOwned::new(tls, meter)),
            rx,
            tx,
            binding,
        })
    }

    fn connect(
        endpoint: SocketAddrV4,
        worker: Option<Ipv4Addr>,
        rendezvous: bool,
        certificate: Vec<u8>,
        key: Vec<u8>,
        pin: &str,
        admission: Admission<'_>,
    ) -> io::Result<Self> {
        let Admission { mut guard, quota } = admission;
        let polled = guard.is_some();
        let mut check = || match guard.as_mut() {
            Some(guard) => guard(),
            None => Ok(()),
        };
        check()?;
        if !endpoint.ip().is_private()
            || endpoint.port() < 1024
            || worker.is_some_and(|w| !w.is_private() || w == *endpoint.ip())
        {
            return Err(invalid(()));
        }
        let mode = KeyExchange::Required;
        let peer = tls::parse_certificate_pin(pin).map_err(invalid)?;
        let cert = CertificateDer::from(certificate);
        let key = PrivateKeyDer::try_from(key).map_err(invalid)?;
        let (rx, tx) = (Bytes::default(), Bytes::default());
        let meter = |socket: TcpStream| -> io::Result<Meter<TcpStream>> {
            socket.set_nonblocking(false)?;
            socket.set_nodelay(true)?;
            let timeout = if polled {
                Duration::from_millis(250)
            } else {
                Duration::from_secs(15)
            };
            socket.set_read_timeout(Some(timeout))?;
            socket.set_write_timeout(Some(timeout))?;
            Ok(Meter {
                socket,
                rx: rx.clone(),
                tx: tx.clone(),
                quota: quota.clone(),
            })
        };
        let label = b"EXPORTER-Kvalah-pair-v1";
        let start = Instant::now();
        let binding;
        let stream: Box<dyn Duplex> = if let Some(ip) = worker {
            let provider = tls::provider(mode);
            let cfg = ServerConfig::builder_with_provider(provider.clone())
                .with_protocol_versions(mode.versions())
                .map_err(invalid)?
                .with_client_cert_verifier(tls::enrolled_client(peer, provider))
                .with_single_cert(vec![cert], key)
                .map_err(invalid)?;
            // Optional owner-operated rendezvous. Both devices dial the same restricted
            // relay. The relay receives neither decryption keys nor a TLS identity.
            let mut sock = if rendezvous {
                meter(TcpStream::connect_timeout(
                    &endpoint.into(),
                    Duration::from_secs(15),
                )?)?
            } else {
                let listener = TcpListener::bind(endpoint)?;
                listener.set_nonblocking(true)?;
                let sock = loop {
                    check()?;
                    if start.elapsed() > Duration::from_secs(150) {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    match listener.accept() {
                        Ok((socket, addr)) if addr.ip() == ip => break meter(socket)?,
                        Ok(_) => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(50))
                        }
                        Err(e) => return Err(e),
                    }
                };
                drop(listener);
                sock
            };
            let mut tls = ServerConnection::new(Arc::new(cfg)).map_err(invalid)?;
            if polled {
                let deadline = Instant::now() + Duration::from_secs(15);
                poll_handshake(&mut check, deadline, || {
                    let transferred = tls.complete_io(&mut sock)?;
                    Ok((transferred, !tls.is_handshaking()))
                })?;
            } else {
                tls.complete_io(&mut sock)?;
            }
            mode.check(&tls, "coordinator", start.elapsed())
                .map_err(invalid)?;
            binding = tls
                .export_keying_material([0; 32], label, None)
                .map_err(invalid)?;
            if !polled {
                sock.socket
                    .set_read_timeout(Some(Duration::from_secs(180)))?;
            }
            Box::new(StreamOwned::new(tls, sock))
        } else {
            let tls = client_tls(endpoint, cert, key, pin)?;
            let mut sock = meter(dial::connect(
                start,
                start + Duration::from_secs(90),
                &mut check,
                Duration::from_millis(600),
                |timeout| TcpStream::connect_timeout(&endpoint.into(), timeout),
            )?)?;
            let (tls, session_binding) =
                finish_client_tls(tls, &mut sock, polled.then_some(&mut check), start)?;
            binding = session_binding;
            if !polled {
                sock.socket
                    .set_read_timeout(Some(Duration::from_secs(180)))?;
            }
            Box::new(StreamOwned::new(tls, sock))
        };
        Ok(Self {
            stream,
            rx,
            tx,
            binding,
        })
    }
}
fn client_tls(
    endpoint: SocketAddrV4,
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    pin: &str,
) -> io::Result<ClientConnection> {
    let cfg = tls::client_config(pin, KeyExchange::Required, Some((cert, key))).map_err(invalid)?;
    ClientConnection::new(cfg, ServerName::IpAddress((*endpoint.ip()).into())).map_err(invalid)
}

fn finish_client_tls(
    mut tls: ClientConnection,
    stream: &mut (impl Read + Write),
    guard: Option<&mut dyn FnMut() -> io::Result<()>>,
    start: Instant,
) -> io::Result<(ClientConnection, [u8; 32])> {
    if let Some(mut guard) = guard {
        poll_handshake(&mut guard, Instant::now() + Duration::from_secs(15), || {
            let transferred = tls.complete_io(stream)?;
            Ok((transferred, !tls.is_handshaking()))
        })?;
    } else {
        tls.complete_io(stream)?;
    }
    KeyExchange::Required
        .check(&tls, "worker", start.elapsed())
        .map_err(invalid)?;
    let binding = tls
        .export_keying_material([0; 32], b"EXPORTER-Kvalah-pair-v1", None)
        .map_err(invalid)?;
    Ok((tls, binding))
}

fn poll_handshake(
    guard: &mut impl FnMut() -> io::Result<()>,
    deadline: Instant,
    mut advance: impl FnMut() -> io::Result<((usize, usize), bool)>,
) -> io::Result<()> {
    poll_io(guard, deadline, || {
        // A successful complete_io can report partial progress on a timed socket.
        // Handshake state, rather than the byte count, governs admission.
        let ((read, written), complete) = advance()?;
        match (complete, read, written) {
            (true, _, _) => Ok(()),
            (false, 0, 0) => Err(io::ErrorKind::UnexpectedEof.into()),
            (false, _, _) => Err(io::ErrorKind::WouldBlock.into()),
        }
    })
}

/// Retry a no-progress syscall, never a decoded response or a partial write.
pub fn poll_io<T>(
    guard: &mut impl FnMut() -> io::Result<()>,
    deadline: Instant,
    mut operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    loop {
        guard()?;
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match operation() {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            result => return result,
        }
    }
}

impl Read for Pair {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.stream.read(b)
    }
}
impl Write for Pair {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.stream.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polled_handshake_waits_for_completion_after_partial_progress() {
        let mut steps = [((700, 900), false), ((110, 0), true)].into_iter();
        let mut checks = 0;
        poll_handshake(
            &mut || {
                checks += 1;
                Ok(())
            },
            Instant::now() + Duration::from_secs(1),
            || Ok(steps.next().expect("handshake step")),
        )
        .unwrap();
        assert_eq!(checks, 2);
        assert!(steps.next().is_none());
    }

    #[test]
    fn polled_handshake_checks_revocation_after_partial_progress() {
        let mut checks = 0;
        let mut steps = 0;
        let error = poll_handshake(
            &mut || {
                checks += 1;
                if checks == 2 {
                    Err(io::ErrorKind::PermissionDenied.into())
                } else {
                    Ok(())
                }
            },
            Instant::now() + Duration::from_secs(1),
            || {
                steps += 1;
                Ok(((700, 900), false))
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(steps, 1);
    }

    #[test]
    fn incomplete_tls_without_progress_closes_the_socket() {
        let error = poll_handshake(
            &mut || Ok(()),
            Instant::now() + Duration::from_secs(1),
            || Ok(((0, 0), false)),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn stalled_io_checks_revocation_before_retry() {
        let mut checked = 0;
        let mut calls = 0;
        let result = poll_io(
            &mut || {
                checked += 1;
                if checked == 2 {
                    Err(io::ErrorKind::PermissionDenied.into())
                } else {
                    Ok(())
                }
            },
            Instant::now() + Duration::from_secs(1),
            || {
                calls += 1;
                Err::<(), _>(io::ErrorKind::WouldBlock.into())
            },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(calls, 1);
    }
}

#[cfg(test)]
mod wire_quota_tests {
    use super::*;

    #[test]
    fn both_directions_share_one_finite_quota() -> io::Result<()> {
        let allowance = WireQuota::new(5)?;
        let first = allowance.reserve(8)?;
        assert_eq!(first, 5);
        assert!(allowance.reserve(1).is_err());
        allowance.finish(first, 2, true);
        let last = Arc::clone(&allowance).reserve(100)?;
        assert_eq!(last, 3);
        allowance.finish(last, 3, false);
        assert_eq!(allowance.traffic(), (2, 3));
        assert!(allowance.reserve(1).is_err());
        assert_eq!(allowance.reserve(0)?, 0);
        Ok(())
    }

    #[test]
    fn concurrent_reads_and_writes_never_exceed_one_reservation() -> io::Result<()> {
        const LIMIT: u64 = 4_099;
        const PARALLEL: usize = 8;
        let allowance = WireQuota::new(LIMIT)?;
        let ready = std::sync::Barrier::new(PARALLEL);
        std::thread::scope(|scope| {
            for index in 0..PARALLEL {
                let ready = &ready;
                let allowance = &allowance;
                scope.spawn(move || {
                    ready.wait();
                    if let Ok(grant) = allowance.reserve(1_024) {
                        allowance.finish(grant, grant, index % 2 == 0);
                    }
                });
            }
        });
        let (rx, tx) = allowance.traffic();
        assert!(rx > 0 && tx > 0);
        assert_eq!(rx + tx, LIMIT);
        assert!(allowance.reserve(1).is_err());
        Ok(())
    }

    #[test]
    fn empty_syscall_returns_only_proven_unused_bytes() -> io::Result<()> {
        let allowance = WireQuota::new(16)?;
        let consumed = allowance.reserve(12)?;
        allowance.finish(consumed, 8, true);
        let retry = allowance.reserve(8)?;
        allowance.finish(retry, 0, true);
        assert_eq!(allowance.traffic(), (8, 0));
        assert_eq!(allowance.reserve(64)?, 8);
        Ok(())
    }
}
