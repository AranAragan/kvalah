//! Single-session opaque TCP rendezvous on an explicitly authorized private LAN.
//! The only protocol carried by the preview is end-to-end pinned TLS. No target
//! dialing, filesystem access, general forwarding or plaintext termination.
#![forbid(unsafe_code)]
use std::{
    env, io,
    net::{Ipv4Addr, Shutdown, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};
fn usage() -> io::Error {
    io::Error::other("expected three distinct private IPv4 addresses")
}
fn address(x: &str) -> io::Result<Ipv4Addr> {
    x.parse::<Ipv4Addr>()
        .ok()
        .filter(Ipv4Addr::is_private)
        .ok_or_else(usage)
}
fn pump(mut a: TcpStream, mut b: TcpStream) -> io::Result<u64> {
    let n = io::copy(&mut a, &mut b)?;
    b.shutdown(Shutdown::Write)?;
    Ok(n)
}
fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [bind, x, y] = args.as_slice() else {
        return Err(usage());
    };
    let (bind, x, y) = (address(bind)?, address(x)?, address(y)?);
    if x == y || bind == x || bind == y {
        return Err(usage());
    }
    let socket = TcpListener::bind((bind, 47542))?;
    socket.set_nonblocking(true)?;
    let start = Instant::now();
    let (mut a, mut b) = (None, None);
    while a.is_none() || b.is_none() {
        if start.elapsed() > Duration::from_secs(120) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match socket.accept() {
            Ok((s, peer)) => {
                s.set_nonblocking(false)?;
                s.set_nodelay(true)?;
                s.set_read_timeout(Some(Duration::from_secs(200)))?;
                s.set_write_timeout(Some(Duration::from_secs(30)))?;
                if peer.ip() == x && a.is_none() {
                    a = Some(s)
                } else if peer.ip() == y && b.is_none() {
                    b = Some(s)
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(30))
            }
            Err(e) => return Err(e),
        }
    }
    drop(socket);
    let (a, b) = (a.unwrap(), b.unwrap());
    let ac = a.try_clone()?;
    let bc = b.try_clone()?;
    let stop_a = a.try_clone()?;
    let stop_b = b.try_clone()?;
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(1800));
        let _ = stop_a.shutdown(Shutdown::Both);
        let _ = stop_b.shutdown(Shutdown::Both);
    });
    let upload = thread::spawn(move || pump(ac, bc));
    let download = pump(b, a)?;
    let upload = upload
        .join()
        .map_err(|_| io::Error::other("interrupted"))??;
    println!("uploaded={upload} downloaded={download}");
    Ok(())
}
