use std::{
    fmt, io,
    time::{Duration, Instant},
};

const ATTEMPT_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug)]
enum End {
    Connect,
    Deadline,
    Cancelled(io::Error),
}

#[derive(Debug, Default)]
struct Attempts {
    count: u32,
    first: Option<io::Error>,
    subsequent: Option<io::Error>,
}

impl Attempts {
    fn record(&mut self, error: io::Error) {
        if self.first.is_none() {
            self.first = Some(error);
        } else {
            self.subsequent = Some(error);
        }
    }

    fn last(&self) -> Option<&io::Error> {
        self.subsequent.as_ref().or(self.first.as_ref())
    }
}

#[derive(Debug)]
struct ConnectFailure {
    attempts: Attempts,
    end: End,
    elapsed: Duration,
    limit: Duration,
}

impl fmt::Display for ConnectFailure {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match &self.end {
            End::Connect => "permanent connect error",
            End::Deadline => "deadline",
            End::Cancelled(_) => "admission cancelled",
        };
        write!(
            fmt,
            "TCP connect: {reason} after {} attempts in {} ms; deadline {} ms after start",
            self.attempts.count,
            self.elapsed.as_millis(),
            self.limit.as_millis(),
        )?;
        if let Some(first) = &self.attempts.first {
            write!(fmt, "; first: {first}")?;
        }
        if let Some(last) = self.attempts.last() {
            write!(fmt, "; last: {last}")?;
        }
        if let End::Cancelled(error) = &self.end {
            write!(fmt, "; admission: {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConnectFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if let End::Cancelled(error) = &self.end {
            return Some(error);
        }
        self.attempts.last().map(|error| error as _)
    }
}

fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
    )
}

pub(super) fn connect<T>(
    start: Instant,
    deadline: Instant,
    guard: &mut impl FnMut() -> io::Result<()>,
    retry_delay: Duration,
    mut dial: impl FnMut(Duration) -> io::Result<T>,
) -> io::Result<T> {
    let mut attempts = Attempts::default();
    let end = 'dial: loop {
        if let Err(error) = guard() {
            break End::Cancelled(error);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break End::Deadline;
        }
        attempts.count += 1;
        match dial(left.min(ATTEMPT_LIMIT)) {
            Ok(connection) => {
                if let Err(error) = guard() {
                    break End::Cancelled(error);
                }
                if Instant::now() >= deadline {
                    break End::Deadline;
                }
                return Ok(connection);
            }
            Err(error) => {
                let retry = retryable(&error);
                attempts.record(error);
                if !retry {
                    break End::Connect;
                }
            }
        }
        let retry_at = deadline.min(Instant::now() + retry_delay);
        loop {
            let wait = retry_at.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                break;
            }
            if let Err(error) = guard() {
                break 'dial End::Cancelled(error);
            }
            std::thread::sleep(wait.min(Duration::from_millis(50)));
        }
    };
    let kind = match &end {
        End::Connect => attempts.last().expect("recorded connect error").kind(),
        End::Deadline => io::ErrorKind::TimedOut,
        End::Cancelled(error) => error.kind(),
    };
    Err(io::Error::new(
        kind,
        ConnectFailure {
            attempts,
            end,
            elapsed: start.elapsed(),
            limit: deadline.saturating_duration_since(start),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(error: &io::Error) -> &ConnectFailure {
        error.get_ref().unwrap().downcast_ref().unwrap()
    }

    #[test]
    fn permanent_access_denial_makes_one_attempt_and_keeps_the_cause() {
        let start = Instant::now();
        let mut dialed = 0;
        #[cfg(windows)]
        let denied = || io::Error::from_raw_os_error(10013);
        #[cfg(not(windows))]
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        let error = connect(
            start,
            start + Duration::from_secs(90),
            &mut || Ok(()),
            Duration::from_millis(600),
            |_| {
                dialed += 1;
                Err::<(), _>(denied())
            },
        )
        .unwrap_err();
        assert_eq!(dialed, 1);
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let trace = failure(&error);
        assert_eq!(trace.attempts.count, 1);
        assert_eq!(trace.attempts.first.as_ref().unwrap().kind(), error.kind());
        assert_eq!(
            trace.attempts.last().unwrap().raw_os_error(),
            denied().raw_os_error()
        );
    }

    #[test]
    fn listener_can_start_between_attempts() {
        let start = Instant::now();
        let mut attempts = [
            Err(io::ErrorKind::ConnectionRefused.into()),
            Ok("connected"),
        ]
        .into_iter();
        let response = connect(
            start,
            start + Duration::from_secs(2),
            &mut || Ok(()),
            Duration::ZERO,
            |_| attempts.next().expect("second connect"),
        )
        .unwrap();
        assert_eq!(response, "connected");
        assert!(attempts.next().is_none());
    }

    #[test]
    fn failure_after_retry_keeps_first_and_last_errors() {
        let start = Instant::now();
        let mut outcomes = [
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::PermissionDenied,
        ]
        .into_iter();
        let error = connect(
            start,
            start + Duration::from_secs(2),
            &mut || Ok(()),
            Duration::ZERO,
            |_| Err::<(), _>(outcomes.next().expect("second connect").into()),
        )
        .unwrap_err();
        let trace = failure(&error);
        assert_eq!(trace.attempts.count, 2);
        assert_eq!(
            trace.attempts.first.as_ref().unwrap().kind(),
            io::ErrorKind::ConnectionRefused
        );
        assert_eq!(
            trace.attempts.last().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn stop_in_backoff_prevents_the_next_attempt() {
        let start = Instant::now();
        let mut checks = 0;
        let error = connect(
            start,
            start + Duration::from_secs(10),
            &mut || {
                checks += 1;
                if checks == 1 {
                    Ok(())
                } else {
                    Err(io::Error::other("local Stop"))
                }
            },
            Duration::from_millis(600),
            |_| Err::<(), _>(io::ErrorKind::ConnectionRefused.into()),
        )
        .unwrap_err();
        assert!(matches!(failure(&error).end, End::Cancelled(_)));
        assert_eq!(failure(&error).attempts.count, 1);
    }

    #[test]
    fn expired_deadline_does_not_dial() {
        let start = Instant::now();
        let error = connect(
            start,
            start,
            &mut || Ok(()),
            Duration::ZERO,
            |_| -> io::Result<()> { panic!("socket opened after deadline") },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(failure(&error).attempts.count, 0);
    }
}
