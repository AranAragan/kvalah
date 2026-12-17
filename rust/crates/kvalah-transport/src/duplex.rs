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
        Self::connect(endpoint, worker, rendezvous, certificate, key, pin, None)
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
            Some(guard),
        )
    }

    fn connect(
        endpoint: SocketAddrV4,
        worker: Option<Ipv4Addr>,
        rendezvous: bool,
        certificate: Vec<u8>,
        key: Vec<u8>,
        pin: &str,
        mut guard: Option<&mut dyn FnMut() -> io::Result<()>>,
    ) -> io::Result<Self> {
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
        let meter = |socket: TcpStream| -> io::Result<Meter> {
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
            let cfg = tls::client_config(pin, mode, Some((cert, key))).map_err(invalid)?;
            let mut tls =
                ClientConnection::new(cfg, ServerName::IpAddress((*endpoint.ip()).into()))
                    .map_err(invalid)?;
            let mut sock = loop {
                check()?;
                match TcpStream::connect_timeout(&endpoint.into(), Duration::from_secs(5)) {
                    Ok(s) => break meter(s)?,
                    Err(e) if start.elapsed() >= Duration::from_secs(90) => return Err(e),
                    Err(_) => std::thread::sleep(Duration::from_millis(600)),
                }
            };
            if polled {
                let deadline = Instant::now() + Duration::from_secs(15);
                poll_handshake(&mut check, deadline, || {
                    let transferred = tls.complete_io(&mut sock)?;
                    Ok((transferred, !tls.is_handshaking()))
                })?;
            } else {
                tls.complete_io(&mut sock)?;
            }
            mode.check(&tls, "worker", start.elapsed())
                .map_err(invalid)?;
            binding = tls
                .export_keying_material([0; 32], label, None)
                .map_err(invalid)?;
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
