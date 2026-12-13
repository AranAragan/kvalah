//! One opt-in native-CPU slot. No workspace paths or bearer secrets in URLs.
//! Mount only behind Kvalah's pinned LocalServer. The owner supplies the
//! enrolled SPKI pair, approved capability and current revocation decision.
use super::*;
use bytes::Bytes;
use hyper::{Method, Request, Response};
use kvalah_transport::{CancellationToken, Channel, Client, RequestBody};
use std::sync::Arc;

/// Locally enrolled pair. Both pins come from the trusted bootstrap, never
/// from a request. Stop the listener and revoke this handle before rotation.
#[derive(Clone)]
pub struct Enrollment {
    signer: String,
    leaf: [u8; 32],
    revoked: CancellationToken,
}
impl Enrollment {
    pub fn new(identity: &PublicIdentity, leaf: [u8; 32], revoked: CancellationToken) -> Self {
        Self {
            signer: key_id(identity),
            leaf,
            revoked,
        }
    }
    pub fn revoke(&self) {
        self.revoked.cancel()
    }
    pub fn allows(&self, req: &Request<Bytes>, identity: &PublicIdentity) -> bool {
        !self.revoked.is_cancelled()
            && self.signer == key_id(identity)
            && req
                .extensions()
                .get::<kvalah_transport::server::VerifiedClient>()
                .is_some_and(|p| p.matches(&self.leaf))
    }
}
const CHALLENGE: &str = "/v2/offload/1/challenge";
const CLAIM: &str = "/v2/offload/1/claim";
const POLL: &str = "/v2/offload/1/cancel";
const COMMIT: &str = "/v2/offload/1/receipt";
pub const BODY_LIMIT: usize = MAX_INPUT + MAX_FRAME + 4;
fn binary(assignment: &Assignment) -> Vec<u8> {
    let mut out = (assignment.wire().len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(assignment.wire());
    out.extend_from_slice(assignment.input());
    out
}

// Optional direct origin connection. Only the five typed messages below may
// traverse it. Both directions retain the exact v1 job, grant and receipt.
const OFFER: &str = "/v2/offload/1/direct/offer";
const SEND: &str = "/v2/offload/1/direct/execute";
const RECONCILE: &str = "/v2/offload/1/direct/reconcile";
const STOP: &str = "/v2/offload/1/direct/cancel";
const ACCEPT: &str = "/v2/offload/1/direct/ack";
const QUERY: &str = "kvalah/offload/reconcile/1";

fn pair(first: &[u8], second: &[u8]) -> Vec<u8> {
    let mut b = (first.len() as u32).to_be_bytes().to_vec();
    b.extend_from_slice(first);
    b.extend_from_slice(second);
    b
}
impl Peer {
    pub async fn direct_offer(
        &self,
        origin: &PublicIdentity,
        worker: &PublicIdentity,
        now: impl Fn() -> u64,
    ) -> Result<Capability> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| Storage)?;
        let nonce = h(&bytes)[..32].to_owned();
        let response = self.post(OFFER, nonce.as_bytes().to_vec()).await?;
        Capability::negotiate(&response, worker, origin, &nonce, now())
    }
    /// Register before the first send. An ambiguous response can only initiate
    /// reconciliation. Neither this method nor the client retries execution.
    pub async fn direct_send(
        &self,
        job: &Assignment,
        store: &mut Journal,
        now: u64,
    ) -> Result<Vec<u8>> {
        job.task.validate(now)?;
        store.register(job)?;
        self.post(SEND, binary(job)).await
    }
    pub async fn direct_reconcile(
        &self,
        job: &Assignment,
        origin: &SignerId,
        now: u64,
    ) -> Result<Vec<u8>> {
        job.task.validate(now)?;
        let challenge = origin.sign(
            QUERY,
            (
                h(job.wire()),
                job.task.grant.expires,
                job.task.grant.generation,
            ),
        )?;
        self.post(RECONCILE, pair(job.wire(), &challenge)).await
    }
    pub async fn direct_ack(&self, job: &Assignment, ack: &[u8]) -> Result<()> {
        let reply = self.post(ACCEPT, pair(job.wire(), ack)).await?;
        if !reply.is_empty() {
            return Err(Invalid);
        }
        Ok(())
    }
    pub async fn direct_cancel(
        &self,
        job: &Assignment,
        origin: &SignerId,
        expires: u64,
    ) -> Result<()> {
        self.post(STOP, pair(job.wire(), &job.cancel(origin, expires)?))
            .await
            .map(|_| ())
    }
}
fn direct(
    worker: &mut Worker<'_>,
    route: &str,
    body: &[u8],
    host: &mut Host<'_>,
) -> Result<Vec<u8>> {
    let now = (host.clock)().wall_ms;
    if route == OFFER {
        if !worker.local.allowed() {
            return Err(Denied);
        }
        return worker.local.announce(
            worker.signer,
            worker.origin,
            std::str::from_utf8(body).map_err(|_| Invalid)?,
            now.saturating_add(15000),
        );
    }
    let d = split(body)?;
    let wire = &d.assignment;
    if route != SEND && d.input.len() > MAX_FRAME {
        return Err(Invalid);
    }
    let task = worker.authenticate(wire)?;
    match route {
        SEND => {
            if d.input.len() != task.bytes as usize
                || h(&d.input) != task.snapshot
                || host.device.backend != Some(kvalah_protocol::dto::Backend::NativeCpu)
            {
                return Err(Invalid);
            }
            let pending = worker.receive(wire, now)?;
            worker.execute(pending, &d.input, host)
        }
        RECONCILE => {
            task.validate(now)?;
            let signed: (String, u64, u32) = verify(&d.input, worker.origin, QUERY)?;
            if signed != (h(wire), task.grant.expires, task.grant.generation) {
                return Err(Denied);
            }
            worker.resend(wire)
        }
        STOP => worker.cancel(wire, &d.input, now).map(|_| vec![]),
        ACCEPT => worker.acknowledge(wire, &d.input).map(|_| vec![]),
        _ => Err(Denied),
    }
}
/// Mount only on an explicitly enabled, peer-restricted TLS listener. The
/// caller supplies a current enrollment decision and its existing local Host.
pub fn serve_direct(
    worker: &mut Worker<'_>,
    req: Request<Bytes>,
    host: &mut Host<'_>,
    binding: &Enrollment,
) -> Response<Bytes> {
    let allowed = binding.allows(&req, worker.origin);
    dispatch(worker, req, host, allowed)
}

pub fn is_stop(req: &Request<Bytes>) -> bool {
    req.uri().path() == STOP
}

pub fn serve_stop(
    worker: &mut Worker<'_>,
    req: Request<Bytes>,
    binding: &Enrollment,
    now: u64,
) -> Response<Bytes> {
    let allowed = binding.allows(&req, worker.origin);
    stop_dispatch(worker, req, allowed, now)
}
pub(super) fn stop_dispatch(
    worker: &mut Worker<'_>,
    req: Request<Bytes>,
    allowed: bool,
    now: u64,
) -> Response<Bytes> {
    let ok = allowed
        && is_stop(&req)
        && req.method() == Method::POST
        && req.uri().authority().is_none()
        && req.uri().query().is_none()
        && req.body().len() <= MAX_FRAME * 2 + 4
        && split(req.body()).is_ok_and(|d| {
            d.input.len() <= MAX_FRAME && worker.cancel(&d.assignment, &d.input, now).is_ok()
        });
    Response::builder()
        .status(if ok { 200 } else { 403 })
        .header("cache-control", "no-store")
        .body(Bytes::new())
        .unwrap_or_default()
}
pub(super) fn dispatch(
    worker: &mut Worker<'_>,
    req: Request<Bytes>,
    host: &mut Host<'_>,
    enrolled: bool,
) -> Response<Bytes> {
    let result = if enrolled
        && req.method() == Method::POST
        && req.uri().authority().is_none()
        && req.uri().query().is_none()
        && req.body().len() <= BODY_LIMIT
    {
        direct(worker, req.uri().path(), req.body(), host)
    } else {
        Err(Denied)
    };
    let (status, b) = match result {
        Ok(v) => (200, v),
        Err(_) => (403, vec![]),
    };
    Response::builder()
        .status(status)
        .header("cache-control", "no-store")
        .body(Bytes::from(b))
        .unwrap_or_default()
}

pub struct Delivery {
    pub assignment: Vec<u8>,
    pub input: Vec<u8>,
}
fn split(bytes: &[u8]) -> Result<Delivery> {
    if bytes.len() > BODY_LIMIT || bytes.len() < 6 {
        return Err(Invalid);
    }
    let n = u32::from_be_bytes(bytes[..4].try_into().map_err(|_| Invalid)?) as usize;
    if !(1..=MAX_FRAME).contains(&n) || bytes.len() <= 4 + n || bytes.len() - 4 - n > MAX_INPUT {
        return Err(Invalid);
    }
    Ok(Delivery {
        assignment: bytes[4..4 + n].to_vec(),
        input: bytes[4 + n..].to_vec(),
    })
}

pub struct Slot {
    origin: SignerId,
    worker: PublicIdentity,
    assignment: Assignment,
    journal: Journal,
    challenge: Option<(String, u64)>,
    pub commits: u32,
    pub duplicates: u32,
}
impl Slot {
    pub fn open(
        origin: SignerId,
        worker: PublicIdentity,
        assignment: Assignment,
        mut journal: Journal,
        now: u64,
    ) -> Result<Self> {
        let t = &assignment.task;
        t.validate(now)?;
        if t.origin != key_id(origin.identity()) || t.worker != key_id(&worker) {
            return Err(Denied);
        }
        journal.db.execute_batch("CREATE TABLE IF NOT EXISTS http_slot (digest TEXT PRIMARY KEY, issued INTEGER NOT NULL DEFAULT 0, cancelled INTEGER NOT NULL DEFAULT 0, revoked INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;")?;
        if journal.state(assignment.wire())?.is_none() {
            journal.register(&assignment)?;
        }
        journal.db.execute(
            "INSERT OR IGNORE INTO http_slot(digest) VALUES (?1)",
            [h(assignment.wire())],
        )?;
        Ok(Self {
            origin,
            worker,
            assignment,
            journal,
            challenge: None,
            commits: 0,
            duplicates: 0,
        })
    }
    pub fn revoke(&mut self) -> Result<()> {
        self.challenge = None;
        self.journal.db.execute(
            "UPDATE http_slot SET revoked=1 WHERE digest=?1",
            [h(self.assignment.wire())],
        )?;
        Ok(())
    }
    pub fn request_cancel(&mut self) -> Result<()> {
        self.journal.db.execute(
            "UPDATE http_slot SET cancelled=1 WHERE digest=?1 AND EXISTS(SELECT 1 FROM job WHERE digest=?1 AND state='issued')",
            [h(self.assignment.wire())],
        )?;
        Ok(())
    }
    fn process(&mut self, path: &str, body: &[u8], now: u64) -> Result<Vec<u8>> {
        if body.len() > MAX_FRAME {
            return Err(Invalid);
        }
        let t = &self.assignment.task;
        let digest = h(self.assignment.wire());
        let (issued, cancel, revoked): (bool, bool, bool) = self.journal.db.query_row(
            "SELECT issued,cancelled,revoked FROM http_slot WHERE digest=?1",
            [&digest],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if revoked {
            return Err(Denied);
        }
        // Redeliver only this exact immutable assignment after a fresh signed
        // challenge. Execution is separately fenced by the worker journal.
        match path {
            CHALLENGE
                if body.is_empty()
                    && !cancel
                    && self.journal.state(self.assignment.wire())?.as_deref() == Some("issued") =>
            {
                t.validate(now)?;
                if let Some((nonce, expiry)) = &self.challenge
                    && now < *expiry
                {
                    return Ok(nonce.as_bytes().to_vec());
                }
                let mut entropy = [0u8; 32];
                getrandom::fill(&mut entropy).map_err(|_| Storage)?;
                let nonce = h(&entropy)[..32].to_owned();
                self.challenge = Some((
                    nonce.clone(),
                    t.grant.expires.min(now.saturating_add(15000)),
                ));
                Ok(nonce.into_bytes())
            }
            CLAIM if !cancel => {
                t.validate(now)?;
                let (nonce, expiry) = self.challenge.as_ref().ok_or(Denied)?;
                if now >= *expiry {
                    return Err(Expired);
                }
                let approved =
                    Capability::negotiate(body, &self.worker, self.origin.identity(), nonce, now)?;
                if t.cap != approved {
                    return Err(Denied);
                }
                if self.journal.db.execute("UPDATE http_slot SET issued=1 WHERE digest=?1 AND cancelled=0 AND revoked=0 AND EXISTS(SELECT 1 FROM job WHERE digest=?1 AND state='issued')",[&digest])?!=1{return Err(Conflict)}
                self.challenge = None;
                Ok(binary(&self.assignment))
            }
            POLL if issued && body == digest.as_bytes() => {
                t.validate(now)?;
                if cancel {
                    self.assignment.cancel(&self.origin, t.grant.expires)
                } else {
                    Ok(vec![])
                }
            }
            COMMIT if issued => {
                let receipt: Receipt = verify(body, &self.worker, RECEIPT)?;
                if cancel && !receipt.cancelled {
                    return Err(Conflict);
                }
                let result = self.journal.deliver_receipt(
                    &self.assignment,
                    &self.worker,
                    body,
                    &self.origin,
                    now,
                )?;
                if result.fresh {
                    self.commits = self.commits.saturating_add(1)
                } else {
                    self.duplicates = self.duplicates.saturating_add(1)
                }
                Ok(result.ack)
            }
            _ => Err(Denied),
        }
    }
    pub fn handle(
        &mut self,
        req: Request<Bytes>,
        now: u64,
        binding: &Enrollment,
    ) -> Response<Bytes> {
        let allowed = binding.allows(&req, &self.worker);
        self.dispatch(req, now, allowed)
    }
    pub(super) fn dispatch(
        &mut self,
        req: Request<Bytes>,
        now: u64,
        enrolled: bool,
    ) -> Response<Bytes> {
        let result = if enrolled
            && req.method() == Method::POST
            && req.uri().query().is_none()
            && req.uri().authority().is_none()
        {
            self.process(req.uri().path(), req.body(), now)
        } else {
            Err(Denied)
        };
        let (status, reply) = match result {
            Ok(x) => (200, x),
            Err(_) => (403, vec![]),
        };
        Response::builder()
            .status(status)
            .header("cache-control", "no-store")
            .body(Bytes::from(reply))
            .unwrap_or_default()
    }
}

pub struct Peer {
    client: Arc<Client>,
    stop: CancellationToken,
}
impl Peer {
    pub fn new(client: Arc<Client>, stop: CancellationToken) -> Self {
        Self { client, stop }
    }
    async fn post(&self, path: &str, data: Vec<u8>) -> Result<Vec<u8>> {
        if !self.client.uses_client_identity() {
            return Err(Denied);
        }
        if self.stop.is_cancelled() {
            return Err(Cancelled);
        }
        if data.len()
            > if path == SEND {
                BODY_LIMIT
            } else {
                MAX_FRAME * 2 + 4
            }
        {
            return Err(Invalid);
        }
        let request = Request::post(path)
            .body(RequestBody::bytes(data))
            .map_err(|_| Invalid)?;
        let mut out = vec![];
        let lane = if path == CLAIM || path == SEND {
            Channel::Data
        } else {
            Channel::Control
        };
        let reply = self
            .client
            .request(lane, request, &mut out, &self.stop)
            .await
            .map_err(|error| {
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "event":"offload_transport_error","route":path,
                        "category":format!("{:?}",error.category),
                        "phase":error.phase.map(|v|format!("{v:?}")),
                        "status":error.http_status
                    })
                );
                if self.stop.is_cancelled() {
                    Cancelled
                } else {
                    Quarantined
                }
            })?;
        if reply.status != 200 {
            return Err(Denied);
        }
        if out.len() > if path == CLAIM { BODY_LIMIT } else { MAX_FRAME } {
            return Err(Invalid);
        }
        Ok(out)
    }
    pub async fn claim(
        &self,
        key: &SignerId,
        origin: &PublicIdentity,
        local: &Capability,
        now: impl Fn() -> u64,
    ) -> Result<Delivery> {
        let challenge = self.post(CHALLENGE, vec![]).await?;
        let nonce = std::str::from_utf8(&challenge).map_err(|_| Invalid)?;
        let offer = local.announce(key, origin, nonce, now().saturating_add(15000))?;
        let d = split(&self.post(CLAIM, offer).await?)?;
        let t: Task = verify(&d.assignment, origin, ASSIGN)?;
        t.validate(now())?;
        if t.origin != key_id(origin)
            || t.worker != key_id(key.identity())
            || &t.cap != local
            || t.bytes as usize != d.input.len()
            || t.snapshot != h(&d.input)
        {
            return Err(Denied);
        }
        Ok(d)
    }
    pub async fn cancellation(&self, assignment: &[u8]) -> Result<Option<Vec<u8>>> {
        let wire = self.post(POLL, h(assignment).into_bytes()).await?;
        Ok((!wire.is_empty()).then_some(wire))
    }
    /// The caller must pass this ACK to Worker::acknowledge before retiring
    /// the durable receipt. On loss, send Worker::resend, never execute.
    pub async fn deliver(&self, receipt: &[u8]) -> Result<Vec<u8>> {
        self.post(COMMIT, receipt.to_vec()).await
    }
}
