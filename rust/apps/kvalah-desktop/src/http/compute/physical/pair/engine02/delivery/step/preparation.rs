//! Bound preparation on the original step TLS stream. This exchange neither
//! grants compute permission nor changes the signed wall-clock deadline.
use super::*;
use std::cell::RefCell;

const VERSION: &str = "kvalah.en.prepare/1";
const MAX: u8 = 32;

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Progress {
    version: String,
    assignment: String,
    sequence: u8,
    ready: bool,
}
impl Progress {
    fn check(&self, assignment: &str, seq: u8) -> io::Result<()> {
        check(
            self.version == VERSION
                && self.assignment == assignment
                && self.sequence == seq
                && seq < MAX
                && (seq + 1 < MAX || self.ready),
        )
    }
}
struct State {
    socket: Pair,
    last: Instant,
    next: u8,
}
pub(super) struct Channel<'a> {
    state: RefCell<State>,
    code: &'a str,
    guard: &'a dyn Fn() -> io::Result<()>,
}
impl<'a> Channel<'a> {
    pub(super) fn new(socket: Pair, code: &'a str, guard: &'a dyn Fn() -> io::Result<()>) -> Self {
        Self {
            state: RefCell::new(State {
                socket,
                last: Instant::now(),
                next: 0,
            }),
            code,
            guard,
        }
    }
    // Every exchange is synchronous and bound to the exact signed job.
    // Send no data from the runtime, GPU or model.
    pub(super) fn tick(&self, ready: bool) -> io::Result<()> {
        (self.guard)()?;
        let mut st = self.state.borrow_mut();
        if !ready && st.last.elapsed() < Duration::from_secs(2) {
            return Ok(());
        }
        let pulse = Progress {
            version: VERSION.into(),
            assignment: self.code.into(),
            sequence: st.next,
            ready,
        };
        pulse.check(self.code, st.next)?;
        send(&mut st.socket, &pulse)?;
        check(recv::<Progress>(&mut st.socket)? == pulse)?;
        st.last = Instant::now();
        st.next += 1;
        (self.guard)()
    }
    pub(super) fn disconnect(self) -> io::Result<Instant> {
        self.tick(true)?;
        drop(self);
        Ok(Instant::now())
    }
    pub(super) fn await_worker(self) -> io::Result<Instant> {
        let mut st = self.state.into_inner();
        for seq in 0..MAX {
            (self.guard)()?;
            let p: Progress = recv(&mut st.socket)?;
            p.check(self.code, seq)?;
            (self.guard)()?;
            send(&mut st.socket, &p)?;
            if p.ready {
                drop(st);
                return Ok(Instant::now());
            }
        }
        Err(invalid())
    }
}

pub(super) fn remaining(elapsed: Duration) -> io::Result<Duration> {
    let time = Duration::from_secs(30)
        .checked_sub(elapsed)
        .filter(|t| *t > Duration::from_secs(8));
    time.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "insufficient isolated step window"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preflight_cannot_extend_the_offline_window() {
        let late = Duration::from_millis(22227);
        assert!(remaining(late).is_err());
        assert_eq!(remaining(Duration::ZERO).unwrap(), Duration::from_secs(30));
        assert!(remaining(Duration::from_secs(22)).is_err());
        assert!(remaining(Duration::from_secs(30)).is_err());
        assert!(remaining(Duration::from_secs(31)).is_err());
    }
    #[test]
    fn bounded_preparation_requires_exact_ack_and_final_ready() {
        let mut msg = Progress {
            version: VERSION.into(),
            assignment: "a".into(),
            sequence: 0,
            ready: false,
        };
        msg.check("a", 0).unwrap();
        assert!(msg.check("b", 0).is_err());
        assert!(msg.check("a", 1).is_err());
        msg.sequence = MAX - 1;
        assert!(msg.check("a", MAX - 1).is_err());
        msg.ready = true;
        msg.check("a", MAX - 1).unwrap();
        msg.sequence = MAX;
        assert!(msg.check("a", MAX).is_err());
        msg.sequence = 0;
        msg.version.clear();
        assert!(msg.check("a", 0).is_err());
    }
}
