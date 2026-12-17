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

fn invalid<T>(_: T) -> io::Error {
    io::Error::other("pair handshake rejected")
}
type Bytes = Arc<AtomicU64>;
struct Meter {
    socket: TcpStream,
    rx: Bytes,
    tx: Bytes,
}
impl Read for Meter {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.socket.read(b)?;
        self.rx.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}
impl Write for Meter {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = self.socket.write(b)?;
        self.tx.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}
pub mod window;
trait Duplex: Read + Write + Send {
    fn poll_bytes(&mut self, out: &mut [u8]) -> io::Result<usize>;
}
// Only the owning thread polls, always through rustls, including already
// decrypted records. Never expose the socket or change another connection.
macro_rules! duplex {
    ($kind:ty) => {
        impl Duplex for StreamOwned<$kind, Meter> {
            fn poll_bytes(&mut self, out: &mut [u8]) -> io::Result<usize> {
                self.sock.socket.set_nonblocking(true)?;
                let result = self.read(out);
                self.sock.socket.set_nonblocking(false)?;
                result
            }
        }
    };
}
duplex!(ServerConnection);
duplex!(ClientConnection);
/// Local transport telemetry. Never exposes a peer address or TLS contents.
pub enum DeliveryEvent {
    Stage(&'static str),
    Connect {
        elapsed: Duration,
        error: Option<(io::ErrorKind, Option<i32>)>,
    },
    RejectedPeer,
}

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
    /// One bounded data frame at the current aggregate automatic rate.
    /// Control records never queue behind an entire object.
    pub async fn data_frame(
        &mut self,
        traffic: &crate::traffic::TrafficController,
        bytes: &[u8],
    ) -> io::Result<usize> {
        self.measured_data_frame(traffic, bytes)
            .await
            .map(|(count, _)| count)
    }
    /// Return time spent acquiring the same automatic bucket, excluding TLS writes.
    pub async fn measured_data_frame(
        &mut self,
        traffic: &crate::traffic::TrafficController,
        bytes: &[u8],
    ) -> io::Result<(usize, Duration)> {
        if bytes.is_empty() || !traffic.is_automatic() {
            return Err(invalid(()));
        }
        let count = traffic.frame_bytes().min(bytes.len());
        let start = Instant::now();
        traffic.send(count).await;
        let pacing = start.elapsed();
        self.write_all(&bytes[..count])?;
        Ok((count, pacing))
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
        Self::open_guarded(endpoint, worker, rendezvous, certificate, key, pin, || {
            Ok(())
        })
    }

    /// The same pinned connection, with an owner check during connection
    /// retries and finite I/O waits for worker-initiated lab transfers.
    pub fn open_guarded(
        endpoint: SocketAddrV4,
        worker: Option<Ipv4Addr>,
        rendezvous: bool,
        certificate: Vec<u8>,
        key: Vec<u8>,
        pin: &str,
        guard: impl Fn() -> io::Result<()>,
    ) -> io::Result<Self> {
        Self::connect(
            endpoint,
            worker,
            rendezvous,
            certificate,
            key,
            pin,
            (guard, |_| {}, 180),
        )
    }

    /// The closed delivery path does not use a relay. Do not retain an
    /// idle peer for the long compute timeout between transfer records.
    pub fn open_delivery(
        endpoint: SocketAddrV4,
        worker: Option<Ipv4Addr>,
        certificate: Vec<u8>,
        key: Vec<u8>,
        pin: &str,
        guard: impl Fn() -> io::Result<()>,
        observe: impl Fn(&'static str),
    ) -> io::Result<Self> {
        Self::open_delivery_observed(endpoint, worker, certificate, key, pin, guard, |event| {
            if let DeliveryEvent::Stage(stage) = event {
                observe(stage);
            }
        })
    }

    /// As open_delivery, including intermediate connect attempts and rejected accepts.
    pub fn open_delivery_observed(
        endpoint: SocketAddrV4,
        worker: Option<Ipv4Addr>,
        certificate: Vec<u8>,
        key: Vec<u8>,
        pin: &str,
        guard: impl Fn() -> io::Result<()>,
        observe: impl Fn(DeliveryEvent),
    ) -> io::Result<Self> {
        Self::connect(
            endpoint,
            worker,
            false,
            certificate,
            key,
            pin,
            (guard, observe, 12),
        )
    }

    fn connect(
        endpoint: SocketAddrV4,
        worker: Option<Ipv4Addr>,
        rendezvous: bool,
        certificate: Vec<u8>,
        key: Vec<u8>,
        pin: &str,
        policy: (impl Fn() -> io::Result<()>, impl Fn(DeliveryEvent), u64),
    ) -> io::Result<Self> {
        let (guard, report, timeout) = policy;
        let observe = |s| report(DeliveryEvent::Stage(s));
        guard()?;
        if !endpoint.ip().is_private()
            || endpoint.port() < 1024
            || worker.is_some_and(|w| !w.is_private() || w == *endpoint.ip())
        {
            return Err(invalid(()));
        }
        let mode = KeyExchange::Required;
        observe("tls_identity");
        let peer = tls::parse_certificate_pin(pin).map_err(invalid)?;
        let cert = CertificateDer::from(certificate);
        let key = PrivateKeyDer::try_from(key).map_err(invalid)?;
        let (rx, tx) = (Bytes::default(), Bytes::default());
        let meter = |socket: TcpStream| -> io::Result<Meter> {
            socket.set_nonblocking(false)?;
            socket.set_nodelay(true)?;
            socket.set_read_timeout(Some(Duration::from_secs(15)))?;
            socket.set_write_timeout(Some(Duration::from_secs(15)))?;
            Ok(Meter {
                socket,
                rx: rx.clone(),
                tx: tx.clone(),
            })
        };
        let label = b"EXPORTER-Kvalah-pair-v1";
        let start = Instant::now();
        let binding;
        let stream: Box<dyn Duplex> = if let Some(ip) = worker {
            observe("tls_server_config");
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
                observe("bind");
                let listener = TcpListener::bind(endpoint)?;
                observe("listening");
                listener.set_nonblocking(true)?;
                let sock = loop {
                    guard()?;
                    if start.elapsed() > Duration::from_secs(150) {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    match listener.accept() {
                        Ok((socket, addr)) if addr.ip() == ip => break meter(socket)?,
                        Ok(_) => report(DeliveryEvent::RejectedPeer),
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
            observe("tcp_connected");
            tls.complete_io(&mut sock)?;
            observe("tls_authenticated");
            mode.check(&tls, "coordinator", start.elapsed())
                .map_err(invalid)?;
            binding = tls
                .export_keying_material([0; 32], label, None)
                .map_err(invalid)?;
            sock.socket
                .set_read_timeout(Some(Duration::from_secs(timeout)))?;
            Box::new(StreamOwned::new(tls, sock))
        } else {
            observe("tls_client_config");
            let cfg = tls::client_config(pin, mode, Some((cert, key))).map_err(invalid)?;
            observe("tls_client_session");
            let mut tls =
                ClientConnection::new(cfg, ServerName::IpAddress((*endpoint.ip()).into()))
                    .map_err(invalid)?;
            observe("tcp_connect");
            let mut sock = loop {
                guard()?;
                let dial = Instant::now();
                let attempt = TcpStream::connect_timeout(&endpoint.into(), Duration::from_secs(5));
                report(DeliveryEvent::Connect {
                    elapsed: dial.elapsed(),
                    error: attempt.as_ref().err().map(|e| (e.kind(), e.raw_os_error())),
                });
                match attempt {
                    Ok(s) => break meter(s)?,
                    Err(e) if start.elapsed() >= Duration::from_secs(90) => return Err(e),
                    Err(_) => std::thread::sleep(Duration::from_millis(600)),
                }
            };
            observe("tcp_connected");
            tls.complete_io(&mut sock)?;
            observe("tls_authenticated");
            mode.check(&tls, "worker", start.elapsed())
                .map_err(invalid)?;
            binding = tls
                .export_keying_material([0; 32], label, None)
                .map_err(invalid)?;
            sock.socket
                .set_read_timeout(Some(Duration::from_secs(timeout)))?;
            Box::new(StreamOwned::new(tls, sock))
        };
        observe("exporter_bound");
        Ok(Self {
            stream,
            rx,
            tx,
            binding,
        })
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
    use std::cell::RefCell;

    #[test]
    fn missing_identity_is_diagnosed_before_any_dial() {
        let stages = RefCell::new(Vec::new());
        let result = Pair::open_delivery_observed(
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 1024),
            None,
            Vec::new(),
            Vec::new(),
            &"a".repeat(64),
            || Ok(()),
            |event| match event {
                DeliveryEvent::Stage(stage) => stages.borrow_mut().push(stage),
                _ => panic!("unexpected connection"),
            },
        );
        assert!(result.is_err());
        assert_eq!(stages.into_inner(), ["tls_identity"]);
    }
}
