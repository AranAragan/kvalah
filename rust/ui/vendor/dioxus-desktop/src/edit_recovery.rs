//! Local Dioxus 0.7.10 patch. Binding does not prove that accept works.
//! Preserve the attempt counter across rebinds until an actual accept.
use std::io;
use std::time::Duration;

pub(super) fn rebind<T>(
    failures: &mut usize,
    mut bind: impl FnMut() -> io::Result<T>,
    mut wait: impl FnMut(Duration),
) -> io::Result<T> {
    let mut last = io::Error::other("repeated accept failure");
    for ms in [0, 50, 200, 500].into_iter().skip(*failures) {
        *failures += 1;
        if ms != 0 {
            wait(Duration::from_millis(ms));
        }
        match bind() {
            Ok(pair) => return Ok(pair),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn reconnect_after_transient_bind_error() {
        let mut n = 0;
        let mut first = true;
        let listener = rebind(
            &mut n,
            || {
                if std::mem::take(&mut first) {
                    return Err(io::ErrorKind::AddrInUse.into());
                }
                TcpListener::bind(("127.0.0.1", 0))
            },
            |_| {},
        )
        .unwrap();
        let _peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        listener.accept().unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn closed_stack_and_persistent_accept_fault_are_bounded() {
        let mut n = 0;
        let mut delay = Duration::ZERO;
        let denied = rebind::<()>(
            &mut n,
            || Err(io::Error::from_raw_os_error(10093)),
            |d| delay += d,
        );
        assert_eq!(denied.unwrap_err().raw_os_error(), Some(10093));
        assert_eq!((n, delay.as_millis()), (4, 750));
        n = 0;
        for _ in 0..4 {
            rebind(&mut n, || Ok(()), |_| {}).unwrap();
        }
        assert!(rebind::<()>(&mut n, || panic!("unexpected bind"), |_| {}).is_err());
    }
}
