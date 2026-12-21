use std::{future::Future, io, time::Duration};
use tokio::time::{Instant, sleep_until};

const INITIAL_DELAY: Duration = Duration::from_millis(50);
const MAX_DELAY: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Backoff {
    retry: Option<(Instant, Duration)>,
}

impl Backoff {
    /// Keep the deadline across cancellations when another select branch wins.
    pub(super) async fn accept<T, Fut: Future<Output = io::Result<T>>>(
        &mut self,
        mut attempt: impl FnMut() -> Fut,
    ) -> io::Result<T> {
        loop {
            if let Some((when, _)) = self.retry {
                sleep_until(when).await;
            }
            match attempt().await {
                Ok(connection) => {
                    self.retry = None;
                    return Ok(connection);
                }
                Err(error) if recoverable(&error) => {
                    let delay = self
                        .retry
                        .map_or(INITIAL_DELAY, |(_, previous)| (previous * 2).min(MAX_DELAY));
                    if self.retry.is_none() {
                        eprintln!("Desktop TCP accept will retry: {error}");
                    }
                    self.retry = Some((Instant::now() + delay, delay));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

fn recoverable(error: &io::Error) -> bool {
    use io::ErrorKind::{
        ConnectionAborted, ConnectionReset, Interrupted, OutOfMemory, TimedOut, WouldBlock,
    };
    if matches!(
        error.kind(),
        ConnectionAborted | ConnectionReset | Interrupted | OutOfMemory | TimedOut | WouldBlock
    ) {
        return true;
    }
    #[cfg(unix)]
    if matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS)
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        const WSAEMFILE: i32 = 10024;
        const WSAENOBUFS: i32 = 10055;
        if matches!(error.raw_os_error(), Some(WSAEMFILE | WSAENOBUFS)) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn transient_error_then_accepts_a_real_connection() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let client = TcpStream::connect(listener.local_addr()?).await?;
        let mut backoff = Backoff::default();
        let mut first = true;
        let start = Instant::now();
        let (_, peer) = backoff
            .accept(|| {
                let fail = std::mem::take(&mut first);
                let listener = &listener;
                async move {
                    if fail {
                        Err(io::ErrorKind::ConnectionAborted.into())
                    } else {
                        listener.accept().await
                    }
                }
            })
            .await?;
        assert_eq!(peer, client.local_addr()?);
        assert!(start.elapsed() >= INITIAL_DELAY);
        assert!(backoff.retry.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn repeated_errors_back_off_while_shutdown_can_win() {
        use std::cell::Cell;
        let mut backoff = Backoff::default();
        let shutdown = CancellationToken::new();
        let count = Cell::new(0);
        let attempted = Notify::new();
        for expected in 1..=3 {
            let interrupt = async {
                attempted.notified().await;
                assert_eq!(count.get(), expected);
                if expected == 3 {
                    shutdown.cancel();
                }
            };
            tokio::select! {
                _ = interrupt => {}
                _ = backoff.accept(|| {
                    count.set(count.get()+1);
                    attempted.notify_one();
                    ready(Err::<(), _>(io::ErrorKind::ConnectionAborted.into()))
                }) => panic!("accepted despite the injected errors"),
            }
        }
        assert!(shutdown.is_cancelled());
        assert_eq!(count.get(), 3);
        let (deadline, delay) = backoff.retry.unwrap();
        assert_eq!(delay, INITIAL_DELAY * 4);
        assert!(Instant::now() < deadline);
    }

    #[tokio::test]
    async fn fatal_error_reaches_the_server() {
        let mut backoff = Backoff::default();
        let error = backoff
            .accept(|| ready(Err::<(), _>(io::ErrorKind::PermissionDenied.into())))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(backoff.retry.is_none());
    }
}
