use super::*;
use std::cell::{Cell, RefCell};

pub(in super::super) struct Trace {
    start: Instant,
    wall: u64,
    stage: Cell<&'static str>,
    auth: Cell<u128>,
    events: RefCell<Vec<(&'static str, u128)>>,
    until: Cell<Option<Instant>>,
}
impl Trace {
    pub(in super::super) fn new() -> io::Result<Self> {
        Ok(Self {
            start: Instant::now(),
            wall: now()?,
            stage: Cell::new("admission"),
            auth: Cell::new(0),
            events: RefCell::new(Vec::new()),
            until: Cell::new(None),
        })
    }
    pub(super) fn elapsed(&self) -> u128 {
        self.start.elapsed().as_micros()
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
            || bound.is_some_and(|v| Instant::now() >= v)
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
            "io_kind":kind,"os_code":error.and_then(io::Error::raw_os_error),"gpu_requested":false}))?;
        }
        result
    }
    pub(super) fn connect(&self) -> io::Result<Pair> {
        let r = &self.registration;
        let leaf = required(self.d, "leaf.der")?;
        check(lab::digest(&leaf) == r.local())?;
        Pair::open_delivery(
            r.endpoint,
            r.coordinator.then_some(r.worker),
            leaf,
            required(self.d, "key.der")?,
            r.peer(),
            || self.active(self.session.expires),
            |s| self.trace.event(s),
        )
    }
    pub(super) fn rotate(&self, g: &Grant, pin: &str, i: usize, index: usize) -> io::Result<()> {
        let remaining = g.layout[i].bytes - index as u64 * AUTOMATIC_START_PART_BYTES
            + g.layout[i + 1..].iter().map(|l| l.bytes).sum::<u64>();
        self.trace.phase("renewal_boundary");
        self.save(
            "renew.json",
            &json!({"deadline":g.deadline,"grant":pin,"object":i,"index":index,
            "remaining":remaining,"at":now()?,"pid":std::process::id(),"batch":self.batch}),
        )?;
        Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "lease checkpoint",
        ))
    }
}
