use super::*;
use kvalah_transport::duplex::DeliveryEvent;
use std::cell::{Cell, RefCell};

// Local elapsed microseconds, connect microseconds, error kind and OS code. No connection parameters.
type Dial = (u64, u64, Option<String>, Option<i32>);

#[derive(Default, Serialize)]
struct Dials {
    // All dials for both opens fit: at most 151 per 90 s with 600 ms backoff.
    attempts: Vec<Dial>,
    truncated: bool,
    rejected_peers: u32,
    connected: u32,
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct InFlight {
    pub object: usize,
    pub index: usize,
    // These are lower bounds at completed writes/reads, never durable bytes.
    pub processed: usize,
    pub data_ack: usize,
}

pub(in super::super) struct Trace {
    start: Instant,
    wall: u64,
    pub(super) part_high_us: Cell<u64>,
    stage: Cell<&'static str>,
    auth: Cell<u128>,
    events: RefCell<Vec<(&'static str, u128)>>,
    until: Cell<Option<Instant>>,
    dials: RefCell<Dials>,
    pub(super) in_flight: Cell<Option<InFlight>>,
}
impl Trace {
    pub(in super::super) fn new() -> io::Result<Self> {
        Ok(Self {
            start: Instant::now(),
            wall: now()?,
            part_high_us: Cell::new(0),
            stage: Cell::new("admission"),
            auth: Cell::new(0),
            events: RefCell::new(Vec::new()),
            until: Cell::new(None),
            dials: RefCell::default(),
            in_flight: Cell::new(None),
        })
    }
    pub(super) fn phase_name(&self) -> &'static str {
        self.stage.get()
    }
    pub(super) fn monotonic_left(&self) -> u64 {
        self.until.get().map_or(0, |end| {
            end.saturating_duration_since(Instant::now()).as_secs()
        })
    }
    pub(super) fn elapsed(&self) -> u128 {
        self.start.elapsed().as_micros()
    }
    fn transport(&self, event: DeliveryEvent) {
        let mut d = self.dials.borrow_mut();
        match event {
            DeliveryEvent::Stage(stage) => {
                if stage == "tcp_connected" {
                    d.connected += 1;
                }
                self.event(stage);
            }
            DeliveryEvent::Connect { elapsed, error } => {
                if d.attempts.len() >= 304 {
                    d.truncated = true;
                    return;
                }
                d.attempts.push((
                    self.elapsed() as u64,
                    elapsed.as_micros() as u64,
                    error.map(|(kind, _)| format!("{kind:?}")),
                    error.and_then(|(_, code)| code),
                ));
            }
            DeliveryEvent::RejectedPeer => d.rejected_peers = d.rejected_peers.saturating_add(1),
        }
    }
    pub(super) fn progress(&self, object: usize, index: usize, processed: usize, data_ack: usize) {
        self.in_flight.set(Some(InFlight {
            object,
            index,
            processed,
            data_ack,
        }));
    }

    pub(super) fn event(&self, stage: &'static str) {
        self.stage.set(stage);
        let mut events = self.events.borrow_mut();
        if events.len() < 32 {
            events.push((stage, self.elapsed()));
        }
    }
    pub(super) fn phase(&self, stage: &'static str) {
        self.stage.set(stage);
    }
    pub(super) fn bind(&self, g: &Grant, anchor: Instant) -> io::Result<()> {
        // The request predates issuance. Deduct one second for rounding.
        // Never reconstruct a monotonic read deadline from a prior process.
        let ttl = g.deadline.checked_sub(g.issued + 1).ok_or_else(invalid)?;
        let until = anchor
            .checked_add(Duration::from_secs(ttl))
            .ok_or_else(invalid)?;
        check(self.until.get().is_none())?;
        self.until.set(Some(until));
        self.time(g.deadline)
    }
    pub(super) fn time(&self, until: u64) -> io::Result<()> {
        let utc = now()?;
        if self
            .wall
            .saturating_add(self.start.elapsed().as_secs())
            .abs_diff(utc)
            > 2
        {
            self.phase("clock_uncertain");
            return Err(io::Error::other("clock continuity lost"));
        }
        let bound = self.until.get();
        if utc.saturating_add(if bound.is_some() { 5 } else { 0 }) >= until
            || bound.is_some_and(|v| {
                v.saturating_duration_since(Instant::now()) <= Duration::from_secs(5)
            })
        {
            self.phase("expired");
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }
    pub(super) fn auth_us(&self) -> u128 {
        self.auth.get()
    }
}

impl Context<'_> {
    pub(super) fn timed_admission(&self, until: u64) -> io::Result<()> {
        let start = Instant::now();
        self.trace.time(until)?;
        let r = &self.registration;
        let s = lab::check(self.path, &self.pin, r.scope()?, false)
            .inspect_err(|_| self.trace.phase("local_authority"))?;
        if s.generation != self.session.generation
            || s.expires != self.session.expires
            || lab::digest(&required(self.d, "engine02.json")?) != self.pin
        {
            self.trace.phase("binding_changed");
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.trace
            .auth
            .set(self.trace.auth_us() + start.elapsed().as_micros());
        self.trace.time(until)
    }
    pub(super) fn observed(&self, mode: &OsStr) -> io::Result<()> {
        let result = self.exchange(mode);
        if mode != "--engine-inspect" {
            let error = result.as_ref().err();
            let kind = error.map(|e| format!("{:?}", e.kind()));
            self.save("terminal.json",&json!({"pid":std::process::id(),"leg":self.leg,"batch":self.batch,
            "at":now()?,"elapsed_us":self.trace.elapsed(),"authority_us":self.trace.auth_us(),
            "events":*self.trace.events.borrow(),"stage":self.trace.stage.get(),"success":result.is_ok(),
            "part_high_us":self.trace.part_high_us.get(),
            "tcp":*self.trace.dials.borrow(),"in_flight":self.trace.in_flight.get(),
            "io_kind":kind,"os_code":error.and_then(io::Error::raw_os_error),"gpu_requested":false}))?;
        }
        result
    }
    pub(super) fn connect(&self) -> io::Result<Pair> {
        self.connect_checked(|| Ok(()))
    }
    pub(super) fn connect_checked(&self, extra: impl Fn() -> io::Result<()>) -> io::Result<Pair> {
        extra()?;
        let r = &self.registration;
        let leaf = required(self.d, "leaf.der")?;
        check(lab::digest(&leaf) == r.local())?;
        Pair::open_delivery_observed(
            r.endpoint,
            r.coordinator.then_some(r.worker),
            leaf,
            required(self.d, "key.der")?,
            r.peer(),
            || {
                extra()?;
                self.active(self.session.expires)
            },
            |s| self.trace.transport(s),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn intermediate_connect_errors_survive_a_later_connection() {
        let trace = Trace::new().unwrap();
        trace.transport(DeliveryEvent::Connect {
            elapsed: trace.start.elapsed(),
            error: Some((io::ErrorKind::TimedOut, Some(10060))),
        });
        trace.transport(DeliveryEvent::RejectedPeer);
        trace.transport(DeliveryEvent::Connect {
            elapsed: trace.start.elapsed(),
            error: None,
        });
        trace.transport(DeliveryEvent::Stage("tcp_connected"));
        let d = trace.dials.borrow();
        assert_eq!(d.attempts.len(), 2);
        assert_eq!(d.attempts[0].3, Some(10060));
        assert_eq!(d.attempts[1].3, None);
        assert_eq!((d.rejected_peers, d.connected), (1, 1));
        assert!(!d.truncated);
        assert_eq!(trace.stage.get(), "tcp_connected");
    }
}
