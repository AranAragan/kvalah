//! Isolated CPU-only contract. The host supplies enrolled public identities,
//! local telemetry, a Governor and a private database. No production listener.
#![forbid(unsafe_code)]
pub mod channel;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};
use kvalah_governor::{Governor, Moment, PermitRequest};
use kvalah_offload::{Control, Workspace, egress::Export};
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::sha256,
};
use kvalah_scheduler::{DeviceSnapshot, Requirement, Workload};
use kvalah_security::PublicIdentity;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const MAX_FRAME: usize = 4096;
const MAX_INPUT: usize = 65536;
const CAPACITY: i64 = 2048;
const ASSIGN: &str = "kvalah/offload/task/1";
const RECEIPT: &str = "kvalah/offload/result/1";
const CANCEL: &str = "kvalah/offload/cancel/1";
const ACK: &str = "kvalah/offload/commit/1";
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Refusal {
    Invalid,
    Denied,
    Expired,
    Conflict,
    Cancelled,
    Quarantined,
    Storage,
    Full,
}
use Refusal::*;
type Result<T> = std::result::Result<T, Refusal>;
impl From<rusqlite::Error> for Refusal {
    fn from(_: rusqlite::Error) -> Self {
        Storage
    }
}
fn h(b: &[u8]) -> String {
    sha256(b).to_string()
}
fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn key_id(p: &PublicIdentity) -> String {
    p.digest().to_string()
}
fn canon<T: Serialize>(v: &T) -> Result<Vec<u8>> {
    let raw = serde_json::to_vec(v).map_err(|_| Invalid)?;
    canonical_json(
        &raw,
        Limits {
            input_bytes: MAX_FRAME,
            output_bytes: MAX_FRAME,
            depth: 10,
            nodes: 160,
        },
    )
    .map_err(|_| Invalid)
}
fn payload<T: Serialize>(scope: &str, v: &T) -> Result<Vec<u8>> {
    canon(&(scope, v))
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Signed<T> {
    body: T,
    signature: String,
}
fn verify<T: Serialize + DeserializeOwned>(
    wire: &[u8],
    key: &PublicIdentity,
    domain: &str,
) -> Result<T> {
    if wire.len() > MAX_FRAME {
        return Err(Invalid);
    }
    let packet: Signed<T> = serde_json::from_slice(wire).map_err(|_| Invalid)?;
    if canon(&packet)? != wire {
        return Err(Invalid);
    }
    key.verify(&payload(domain, &packet.body)?, &packet.signature)
        .map_err(|_| Denied)?;
    Ok(packet.body)
}
/// Dedicated key. No general-purpose signing API is exported.
pub struct SignerId {
    key: SigningKey,
    public: PublicIdentity,
}
impl SignerId {
    pub fn new(key: SigningKey) -> Result<Self> {
        let der = key
            .verifying_key()
            .to_public_key_der()
            .map_err(|_| Invalid)?;
        let public =
            PublicIdentity::from_spki_b64(&STANDARD.encode(der.as_bytes())).map_err(|_| Invalid)?;
        Ok(Self { key, public })
    }
    pub fn identity(&self) -> &PublicIdentity {
        &self.public
    }
    fn sign<T: Serialize>(&self, domain: &str, body: T) -> Result<Vec<u8>> {
        let signature = STANDARD.encode(self.key.sign(&payload(domain, &body)?).to_bytes());
        canon(&Signed { body, signature })
    }
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Capability {
    pub version: u8,
    pub operation: String,
    pub backend: String,
    pub memory: u64,
    pub model: Option<String>,
    pub max_context: u16,
    pub proof: String,
    pub available: bool,
    pub policy: String,
    pub runtime: String,
}
impl Capability {
    pub fn cpu(policy_digest: String, available: bool) -> Self {
        Self {
            version: 1,
            operation: "sha256".into(),
            backend: "native-cpu".into(),
            memory: 8 << 20,
            model: None,
            max_context: 0,
            proof: "whole-input/1".into(),
            available,
            policy: policy_digest,
            runtime: "rust-offload-hash/1".into(),
        }
    }
    fn allowed(&self) -> bool {
        hex(&self.policy, 64) && self == &Self::cpu(self.policy.clone(), true)
    }
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub id: String,
    pub generation: u32,
    pub nonce: String,
    pub expires: u64,
    pub wall_ms: u32,
    pub result_limit: u32,
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Task {
    origin: String,
    worker: String,
    grant: Grant,
    cap: Capability,
    scope: String,
    snapshot: String,
    manifest: String,
    bytes: u32,
    cancel: String,
}
impl Task {
    fn validate(&self, now: u64) -> Result<()> {
        let g = &self.grant;
        if !hex(&g.id, 32)
            || !hex(&g.nonce, 32)
            || g.generation == 0
            || g.expires > 9_007_199_254_740_991
            || !(100..=30000).contains(&g.wall_ms)
            || !(1536..=4096).contains(&g.result_limit)
            || !hex(&self.origin, 64)
            || !hex(&self.worker, 64)
            || self.origin == self.worker
            || !hex(&self.scope, 64)
            || !hex(&self.snapshot, 64)
            || !(1..=MAX_INPUT).contains(&(self.bytes as usize))
            || self.cancel != "exact-generation/1"
            || !self.cap.allowed()
        {
            return Err(Invalid);
        }
        if g.expires <= now || g.expires - now > 120000 {
            return Err(Expired);
        }
        if self.manifest != manifest(&self.scope, self.bytes, &self.snapshot)? {
            return Err(Invalid);
        }
        Ok(())
    }
}
fn manifest(scope: &str, bytes: u32, digest: &str) -> Result<String> {
    Ok(h(&canon(&(
        "kvalah/offload/manifest/1",
        scope,
        "input",
        bytes,
        digest,
    ))?))
}
/// A new assignment can only originate from explicitly authorized local bytes.
pub struct Assignment {
    task: Task,
    wire: Vec<u8>,
    input: Export,
}
impl Assignment {
    pub fn issue(
        key: &SignerId,
        input: Export,
        grant: Grant,
        cap: Capability,
        now: u64,
    ) -> Result<Self> {
        let snapshot = h(input.as_bytes());
        let bytes = input.as_bytes().len() as u32;
        let task = Task {
            origin: key_id(key.identity()),
            worker: input.worker().into(),
            grant,
            cap,
            scope: input.scope().into(),
            manifest: manifest(input.scope(), bytes, &snapshot)?,
            snapshot,
            bytes,
            cancel: "exact-generation/1".into(),
        };
        task.validate(now)?;
        Ok(Self {
            wire: key.sign(ASSIGN, &task)?,
            task,
            input,
        })
    }
    pub fn wire(&self) -> &[u8] {
        &self.wire
    }
    pub fn input(&self) -> &[u8] {
        self.input.as_bytes()
    }
    pub fn cancel(&self, origin: &SignerId, expires: u64) -> Result<Vec<u8>> {
        if key_id(origin.identity()) != self.task.origin || expires > self.task.grant.expires {
            return Err(Denied);
        }
        origin.sign(
            CANCEL,
            Action {
                assignment: h(&self.wire),
                generation: self.task.grant.generation,
                expires,
            },
        )
    }
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Action {
    assignment: String,
    generation: u32,
    expires: u64,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(deny_unknown_fields)]
struct Receipt {
    assignment: String,
    origin: String,
    worker: String,
    task: String,
    generation: u32,
    snapshot: String,
    model: Option<String>,
    backend: String,
    range: [u32; 2],
    output: Option<String>,
    output_digest: String,
    verified: bool,
    cancelled: bool,
    elapsed_ms: u32,
    terminal: String,
}
impl Receipt {
    fn new(t: &Task, assignment: String, output: Option<String>, elapsed_ms: u32) -> Self {
        let cancelled = output.is_none();
        let output_digest = h(output.as_deref().unwrap_or("").as_bytes());
        Self {
            assignment,
            origin: t.origin.clone(),
            worker: t.worker.clone(),
            task: t.grant.id.clone(),
            generation: t.grant.generation,
            snapshot: t.snapshot.clone(),
            model: None,
            backend: t.cap.backend.clone(),
            range: [0, if cancelled { 0 } else { t.bytes }],
            output,
            output_digest,
            verified: !cancelled,
            cancelled,
            elapsed_ms,
            terminal: if cancelled { "cancelled" } else { "complete" }.into(),
        }
    }
}

/// One private, exclusively managed database per role. The caller must supply a
/// dedicated connection and exclude live executors before restart recovery.
pub struct Journal {
    db: Connection,
}
type Prior = (u32, String, String);
fn prior(db: &Connection, t: &Task) -> Result<Option<Prior>> {
    Ok(db.query_row("SELECT gen,digest,state FROM journal_entries WHERE origin=?1 AND task=?2 ORDER BY gen DESC LIMIT 1",params![t.origin,t.grant.id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?)
}
fn transition(db: &Connection, digest: &str, from: &str, to: &str) -> Result<()> {
    if db.execute(
        "UPDATE job SET state=?1 WHERE digest=?2 AND state=?3",
        params![to, digest, from],
    )? != 1
    {
        return Err(Conflict);
    }
    Ok(())
}
impl Journal {
    pub fn new(db: Connection) -> Result<Self> {
        db.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;
 CREATE TABLE IF NOT EXISTS job(origin TEXT NOT NULL,task TEXT NOT NULL,gen INTEGER NOT NULL,
 nonce TEXT NOT NULL,digest TEXT NOT NULL UNIQUE,state TEXT NOT NULL,receipt BLOB,
 PRIMARY KEY(origin,task,gen),UNIQUE(origin,nonce)) WITHOUT ROWID;
 CREATE TABLE IF NOT EXISTS sealed(origin TEXT NOT NULL, task TEXT NOT NULL, gen INTEGER NOT NULL,
 nonce TEXT NOT NULL, digest TEXT NOT NULL UNIQUE, state TEXT NOT NULL, receipt BLOB NOT NULL,
 PRIMARY KEY(origin,task,gen), UNIQUE(origin,nonce)) WITHOUT ROWID;
 CREATE TABLE IF NOT EXISTS closed_records(
 seq INTEGER PRIMARY KEY, origin TEXT NOT NULL,task TEXT NOT NULL,gen INTEGER NOT NULL,
 nonce TEXT NOT NULL,digest TEXT NOT NULL UNIQUE,state TEXT NOT NULL,receipt BLOB,
 UNIQUE(origin,task,gen), UNIQUE(origin,nonce),
 CHECK((state='rejected' AND receipt IS NULL) OR
       (state IN ('committed','reconciled') AND receipt IS NOT NULL)));
 CREATE VIEW IF NOT EXISTS journal_entries AS
 SELECT * FROM job UNION ALL SELECT * FROM sealed UNION ALL
 SELECT origin,task,gen,nonce,digest,state,receipt FROM closed_records;
 CREATE TRIGGER IF NOT EXISTS closed_replay BEFORE INSERT ON job
 WHEN EXISTS(SELECT 1 FROM closed_records WHERE origin=NEW.origin AND task=NEW.task AND gen>=NEW.gen)
 OR EXISTS(SELECT 1 FROM closed_records WHERE origin=NEW.origin AND nonce=NEW.nonce)
 OR EXISTS(SELECT 1 FROM closed_records WHERE digest=NEW.digest)
 BEGIN SELECT RAISE(ABORT,'closed operation'); END;",
        )?;
        Ok(Self { db })
    }
    fn insert(&mut self, t: &Task, digest: &str, initial: &str) -> Result<()> {
        let txn = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some((generation, _, state)) = prior(&txn, t)?
            && (generation >= t.grant.generation
                || !matches!(state.as_str(), "reconciled" | "committed" | "rejected"))
        {
            return Err(Conflict);
        }
        if txn.query_row("SELECT EXISTS(SELECT 1 FROM journal_entries WHERE origin=?1 AND nonce=?2) OR EXISTS(SELECT 1 FROM journal_entries WHERE digest=?3)",params![t.origin,t.grant.nonce,digest],|r|r.get::<_,bool>(0))?{
            return Err(Conflict);
        }
        if txn.query_row("SELECT COUNT(*) FROM job", [], |r| r.get::<_, i64>(0))? >= CAPACITY {
            Self::compact(&txn)?;
        }
        if txn.execute("INSERT OR IGNORE INTO job(origin,task,gen,nonce,digest,state) VALUES(?1,?2,?3,?4,?5,?6)",params![t.origin,t.grant.id,t.grant.generation,t.grant.nonce,digest,initial])?!=1{return Err(Conflict)}
        // A concurrently delivered cancellation must see either no row or a verified task.
        if initial == "received" {
            transition(&txn, digest, initial, "verified")?;
        }
        txn.commit()?;
        Ok(())
    }
    // Pressure, never expiry, initiates rotation. Preserve every origin receipt
    // (the signed ACK might be lost) and the worker's generation/nonce barrier.
    // Copy, removal and new job are a single transaction.
    fn compact(tx: &rusqlite::Transaction<'_>) -> Result<()> {
        // Denials carry no success receipt. Move their replay keys directly
        // to cold storage. No inflight or uncertain state is eligible.
        let denied = tx.execute(
            "INSERT INTO closed_records(origin,task,gen,nonce,digest,state,receipt)
             SELECT origin,task,gen,nonce,digest,state,NULL FROM job WHERE state='rejected'
             AND receipt IS NULL ORDER BY origin,task,gen LIMIT 256",
            [],
        )?;
        if denied > 0 {
            let removed=tx.execute("DELETE FROM job WHERE state='rejected' AND receipt IS NULL
                AND EXISTS(SELECT 1 FROM closed_records c WHERE c.digest=job.digest AND c.state='rejected')",[])?;
            return if denied == removed {
                Ok(())
            } else {
                Err(Storage)
            };
        }
        let mut room =
            16_384i64 - tx.query_row("SELECT count(*) FROM sealed", [], |r| r.get::<_, i64>(0))?;
        if room < 0 {
            return Err(Storage);
        }
        if room == 0 {
            // Rotate the entire sealed epoch under the writer transaction.
            // Its exact receipts and permanent nonce barriers stay queryable.
            let archived = tx.execute(
                "INSERT INTO closed_records(origin,task,gen,nonce,digest,state,receipt)
                SELECT origin,task,gen,nonce,digest,state,receipt FROM sealed
                WHERE state IN ('committed','reconciled') ORDER BY origin,task,gen",
                [],
            )?;
            if archived != 16_384 || tx.execute("DELETE FROM sealed", [])? != archived {
                return Err(Storage);
            }
            room = 16_384;
        }
        let changed = tx.execute(
            "INSERT INTO sealed SELECT origin,task,gen,nonce,digest,state,receipt FROM job
            WHERE state IN ('committed','reconciled') AND receipt IS NOT NULL
            ORDER BY origin,task,gen LIMIT ?1",
            [room.min(256)],
        )?;
        if changed == 0 {
            return Err(Full);
        }
        // Keep the digest of a fully acknowledged worker receipt for duplicate ACKs.
        let mut q=tx.prepare("SELECT digest,receipt FROM job WHERE state='reconciled' AND EXISTS(SELECT 1 FROM sealed s WHERE s.digest=job.digest)")?;
        let rows = q
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(q);
        for (d, raw) in rows {
            tx.execute(
                "UPDATE sealed SET receipt=?1 WHERE digest=?2",
                params![h(&raw).as_bytes(), d],
            )?;
        }
        if tx.execute("DELETE FROM job WHERE state IN ('reconciled','committed') AND EXISTS(SELECT 1 FROM sealed s WHERE s.digest=job.digest AND s.state=job.state)",[])?!=changed{
            return Err(Storage)
        }
        Ok(())
    }
    /// Persist the origin's exact intent before dispatch.
    pub fn register(&mut self, assignment: &Assignment) -> Result<()> {
        self.insert(&assignment.task, &h(assignment.wire()), "issued")
    }
    pub fn after_restart(&mut self) -> Result<usize> {
        Ok(self.db.execute("UPDATE job SET state='quarantined' WHERE state IN ('received','verified','admitted','started','running','cancelling','terminal')",[])?)
    }
    pub fn state(&self, assignment: &[u8]) -> Result<Option<String>> {
        if assignment.len() > MAX_FRAME {
            return Err(Invalid);
        }
        Ok(self
            .db
            .query_row(
                "SELECT state FROM journal_entries WHERE digest=?1",
                [h(assignment)],
                |r| r.get(0),
            )
            .optional()?)
    }
    /// Transport delivery. Only the current generation can produce a new effect.
    /// A historical replay can recover an ACK, never an output or a fresh grant.
    pub fn deliver_receipt(
        &mut self,
        assignment: &Assignment,
        worker: &PublicIdentity,
        wire: &[u8],
        origin: &SignerId,
        now: u64,
    ) -> Result<Commit> {
        if self.state(assignment.wire())?.as_deref() != Some("committed") {
            return self.commit(assignment, worker, wire, origin, now);
        }
        let t = &assignment.task;
        if wire.len() > t.grant.result_limit as usize
            || t.origin != key_id(origin.identity())
            || t.worker != key_id(worker)
            || h(assignment.input()) != t.snapshot
        {
            return Err(Denied);
        }
        let original: Task = verify(assignment.wire(), origin.identity(), ASSIGN)?;
        if &original != t {
            return Err(Invalid);
        }
        let digest = h(assignment.wire());
        let receipt: Receipt = verify(wire, worker, RECEIPT)?;
        let expected = Receipt::new(
            t,
            digest.clone(),
            (!receipt.cancelled).then(|| h(assignment.input())),
            receipt.elapsed_ms,
        );
        if receipt != expected || receipt.elapsed_ms > t.grant.wall_ms {
            return Err(Invalid);
        }
        let stored:Vec<u8>=self.db.query_row(
            "SELECT receipt FROM journal_entries WHERE origin=?1 AND task=?2 AND gen=?3 AND nonce=?4 AND digest=?5 AND state='committed'",
            params![t.origin,t.grant.id,t.grant.generation,t.grant.nonce,digest],|r|r.get(0)
        ).optional()?.ok_or(Conflict)?;
        if stored != wire {
            return Err(Conflict);
        }
        Ok(Commit {
            fresh: false,
            output: None,
            ack: origin.sign(ACK, (digest, h(wire)))?,
        })
    }

    /// The caller must restore the authorized input (or recover it from its own
    /// encrypted store) before it can commit a signed result.
    pub fn commit(
        &mut self,
        assignment: &Assignment,
        worker: &PublicIdentity,
        wire: &[u8],
        origin: &SignerId,
        now: u64,
    ) -> Result<Commit> {
        let t = &assignment.task;
        if wire.len() > t.grant.result_limit as usize
            || t.origin != key_id(origin.identity())
            || t.worker != key_id(worker)
        {
            return Err(Denied);
        }
        let receipt: Receipt = verify(wire, worker, RECEIPT)?;
        let digest = h(assignment.wire());
        let expected = Receipt::new(
            t,
            digest.clone(),
            (!receipt.cancelled).then(|| h(assignment.input())),
            receipt.elapsed_ms,
        );
        if receipt != expected
            || receipt.elapsed_ms > t.grant.wall_ms
            || h(assignment.input()) != t.snapshot
        {
            return Err(Invalid);
        }
        let txn = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (_, registered, state) = prior(&txn, t)?.ok_or(Conflict)?;
        if registered != digest {
            return Err(Conflict);
        }
        let fresh = match state.as_str() {
            "issued" => {
                t.validate(now)?;
                let changed=txn.execute("UPDATE job SET state='committed',receipt=?1 WHERE digest=?2 AND state='issued'",params![wire,digest])?;
                if changed != 1 {
                    return Err(Conflict);
                }
                true
            }
            "committed" => {
                let stored: Vec<u8> = txn.query_row(
                    "SELECT receipt FROM journal_entries WHERE digest=?1 AND state='committed'",
                    [&digest],
                    |row| row.get(0),
                )?;
                if stored != wire {
                    return Err(Conflict);
                }
                false
            }
            _ => return Err(Conflict),
        };
        txn.commit()?;
        let ack = origin.sign(ACK, (digest, h(wire)))?;
        Ok(Commit {
            fresh,
            output: receipt.output,
            ack,
        })
    }
}
pub struct Commit {
    pub fresh: bool,
    pub output: Option<String>,
    pub ack: Vec<u8>,
}
/// Only construct after transport peer authentication. Identity pins are external
/// to the task. The capability is a local policy input, not a remote telemetry claim.
pub struct Worker<'a> {
    pub signer: &'a SignerId,
    pub origin: &'a PublicIdentity,
    pub local: Capability,
    pub store: &'a mut Journal,
}
/// Redelivery can observe an earlier result but cannot grant a second permit.
pub enum Redelivery {
    New(Box<Pending>),
    Receipt(Vec<u8>),
    Existing(String),
}
pub struct Pending {
    task: Task,
    digest: String,
}
pub struct Host<'a> {
    pub governor: &'a mut Governor,
    pub device: &'a DeviceSnapshot,
    pub workspace: &'a Workspace,
    pub clock: &'a dyn Fn() -> Moment,
    pub control: &'a Control,
}
impl Worker<'_> {
    fn authenticate(&self, wire: &[u8]) -> Result<Task> {
        let t: Task = verify(wire, self.origin, ASSIGN)?;
        if t.worker != key_id(self.signer.identity())
            || t.origin != key_id(self.origin)
            || self.local != t.cap
            || !self.local.allowed()
        {
            return Err(Denied);
        }
        Ok(t)
    }
    pub fn receive_once(&mut self, wire: &[u8], now: u64) -> Result<Redelivery> {
        let t = self.authenticate(wire)?;
        t.validate(now)?;
        if let Some(state) = self.store.state(wire)? {
            if prior(&self.store.db, &t)?.is_none_or(|(_, digest, _)| digest != h(wire)) {
                return Err(Conflict);
            }
            return if state == "persisted" {
                self.resend(wire).map(Redelivery::Receipt)
            } else {
                Ok(Redelivery::Existing(state))
            };
        }
        self.receive(wire, now)
            .map(|p| Redelivery::New(Box::new(p)))
    }
    pub fn receive(&mut self, wire: &[u8], now: u64) -> Result<Pending> {
        let task = self.authenticate(wire)?;
        task.validate(now)?;
        let digest = h(wire);
        self.store.insert(&task, &digest, "received")?;
        Ok(Pending { task, digest })
    }
    pub fn resend(&self, wire: &[u8]) -> Result<Vec<u8>> {
        let t = self.authenticate(wire)?;
        let d = h(wire);
        if prior(&self.store.db, &t)?.is_none_or(|(_, h, _)| h != d) {
            return Err(Conflict);
        }
        let bytes: Vec<u8> = self.store.db.query_row(
            "SELECT receipt FROM job WHERE digest=?1 AND state IN ('persisted','reconciled')",
            [&d],
            |r| r.get(0),
        )?;
        let r: Receipt = verify(&bytes, self.signer.identity(), RECEIPT)?;
        if r.assignment != d {
            return Err(Conflict);
        }
        Ok(bytes)
    }
    pub fn acknowledge(&mut self, wire: &[u8], ack: &[u8]) -> Result<()> {
        let (assignment, receipt): (String, String) = verify(ack, self.origin, ACK)?;
        let t = self.authenticate(wire)?;
        if assignment != h(wire)
            || prior(&self.store.db, &t)?.is_none_or(|(_, d, _)| d != assignment)
        {
            return Err(Denied);
        }
        if let Some(saved) = self
            .store
            .db
            .query_row(
                "SELECT receipt FROM sealed WHERE digest=?1 AND state='reconciled' UNION ALL SELECT receipt FROM closed_records WHERE digest=?1 AND state='reconciled'",
                [&assignment],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
        {
            return if receipt.as_bytes() == saved {
                Ok(())
            } else {
                Err(Denied)
            };
        }
        if receipt != h(&self.resend(wire)?) {
            return Err(Denied);
        }
        if self.store.state(wire)?.as_deref() == Some("reconciled") {
            return Ok(());
        }
        transition(&self.store.db, &assignment, "persisted", "reconciled")
    }
    /// A second connection can signal a running synchronous hash between blocks.
    pub fn cancel(&mut self, wire: &[u8], cancel: &[u8], now: u64) -> Result<()> {
        let t = self.authenticate(wire)?;
        t.validate(now)?;
        let a: Action = verify(cancel, self.origin, CANCEL)?;
        let digest = h(wire);
        if a.assignment != digest
            || a.generation != t.grant.generation
            || a.expires > t.grant.expires
            || a.expires <= now
        {
            return Err(Denied);
        }
        let txn = self
            .store
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (_, registered, state) = prior(&txn, &t)?.ok_or(Conflict)?;
        if registered != digest {
            return Err(Conflict);
        }
        match state.as_str() {
            "received" | "verified" | "admitted" | "started" | "running" => {
                transition(&txn, &digest, &state, "cancelling")?
            }
            "cancelling" => (),
            "persisted" | "reconciled" => {
                let wire: Vec<u8> =
                    txn.query_row("SELECT receipt FROM job WHERE digest=?1", [&digest], |r| {
                        r.get(0)
                    })?;
                let r: Receipt = verify(&wire, self.signer.identity(), RECEIPT)?;
                if !r.cancelled || r.assignment != digest {
                    return Err(Conflict);
                }
            }
            _ => return Err(Conflict),
        }
        txn.commit()?;
        Ok(())
    }
    fn state_for(&self, p: &Pending) -> Result<String> {
        if p.task.worker != key_id(self.signer.identity())
            || p.task.origin != key_id(self.origin)
            || self.local != p.task.cap
            || !self.local.allowed()
        {
            return Err(Denied);
        }
        let (generation, digest, state) = prior(&self.store.db, &p.task)?.ok_or(Conflict)?;
        if generation != p.task.grant.generation || digest != p.digest {
            return Err(Conflict);
        }
        Ok(state)
    }
    fn finish(&mut self, p: &Pending, output: Option<String>, elapsed: u32) -> Result<Vec<u8>> {
        let txn = self
            .store
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state: String =
            txn.query_row("SELECT state FROM job WHERE digest=?1", [&p.digest], |r| {
                r.get(0)
            })?;
        let output = match state.as_str() {
            "running" => output,
            "cancelling" => None,
            _ => return Err(Conflict),
        };
        transition(&txn, &p.digest, &state, "terminal")?;
        let wire = self.signer.sign(
            RECEIPT,
            Receipt::new(&p.task, p.digest.clone(), output, elapsed),
        )?;
        if wire.len() > p.task.grant.result_limit as usize {
            return Err(Full);
        }
        if txn.execute(
            "UPDATE job SET state='persisted',receipt=?1 WHERE digest=?2 AND state='terminal'",
            params![&wire, p.digest],
        )? != 1
        {
            return Err(Conflict);
        }
        txn.commit()?;
        Ok(wire)
    }
}
impl Assignment {
    /// Reconstitute a dispatch after restart from the exact signed wire and fresh,
    /// explicit export authorization for the same immutable bytes.
    pub fn restore(wire: &[u8], input: Export, origin: &PublicIdentity) -> Result<Self> {
        let task: Task = verify(wire, origin, ASSIGN)?;
        if task.worker != input.worker()
            || task.scope != input.scope()
            || task.origin != key_id(origin)
            || task.snapshot != h(input.as_bytes())
            || task.bytes as usize != input.as_bytes().len()
        {
            return Err(Invalid);
        }
        Ok(Self {
            task,
            wire: wire.to_vec(),
            input,
        })
    }
}
impl Worker<'_> {
    /// Synchronous bounded CPU execution. Should the process crash before the terminal
    /// transaction, recovery fences the row. There is no implicit retry or GPU dispatch.
    pub fn execute(&mut self, p: Pending, input: &[u8], host: &mut Host<'_>) -> Result<Vec<u8>> {
        let state = self.state_for(&p)?;
        let start = (host.clock)();
        if let Err(reason) = p.task.validate(start.wall_ms) {
            self.store.db.execute("UPDATE job SET state='quarantined' WHERE digest=?1 AND state IN ('verified','cancelling')",[&p.digest])?;
            return Err(reason);
        }
        if state == "cancelling" {
            return self.finish(&p, None, 0);
        }
        if state != "verified" {
            return Err(Conflict);
        }
        let reject = |problem| -> Result<Vec<u8>> {
            transition(&self.store.db, &p.digest, "verified", "rejected")?;
            Err(problem)
        };
        if input.len() != p.task.bytes as usize || h(input) != p.task.snapshot {
            return reject(Invalid);
        }
        if host.workspace.check_import(input, host.control).is_err() {
            return reject(Denied);
        }
        let Some(backend) = host.device.backend.clone() else {
            return reject(Denied);
        };
        let request = Requirement {
            workload: Workload::Offload,
            backend,
            runtime: None,
            model: None,
            context: 0,
            ram_bytes: p.task.cap.memory,
            vram_bytes: 0,
            disk_bytes: MAX_FRAME as u64,
            traffic_bytes: (input.len() + 2 * MAX_FRAME) as u64,
            calibration: None,
        };
        let duration = (p.task.grant.expires - start.wall_ms).min(u64::from(p.task.grant.wall_ms));
        let deadline = start.monotonic_ms.checked_add(duration).ok_or(Invalid)?;
        let permit = match host.governor.reserve(
            PermitRequest {
                resource: "offload",
                job: &p.digest,
                deadline_ms: deadline,
                requirement: &request,
                device: host.device,
            },
            start,
        ) {
            Ok(v) => v,
            Err(_) => return reject(Denied),
        };
        let result = (|| {
            for (from, to) in [
                ("verified", "admitted"),
                ("admitted", "started"),
                ("started", "running"),
            ] {
                match transition(&self.store.db, &p.digest, from, to) {
                    Ok(()) => (),
                    Err(Conflict) if self.state_for(&p)? == "cancelling" => {
                        return self.finish(&p, None, 0);
                    }
                    Err(e) => return Err(e),
                }
            }
            let active = |gov: &mut Governor, at: Moment| {
                at.wall_ms >= start.wall_ms
                    && at.wall_ms < p.task.grant.expires
                    && at.monotonic_ms >= start.monotonic_ms
                    && at.monotonic_ms < deadline
                    && host.control.check().is_ok()
                    && gov.active(&permit, at)
            };
            let mut cancelled = false;
            // Recheck the persisted cancellation signal while streaming the actual input.
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            for block in input.chunks(4096) {
                if self.state_for(&p)? == "cancelling" || !active(host.governor, (host.clock)()) {
                    cancelled = true;
                    break;
                }
                hasher.update(block);
            }
            let output = (!cancelled).then(|| {
                kvalah_core::Sha256Digest::from_bytes(hasher.finalize().into()).to_string()
            });
            let end = (host.clock)();
            let elapsed = end.monotonic_ms.saturating_sub(start.monotonic_ms);
            if !active(host.governor, end) {
                self.store.db.execute("UPDATE job SET state='quarantined' WHERE digest=?1 AND state IN ('running','cancelling')",[&p.digest])?;
                return Err(Quarantined);
            }
            self.finish(&p, output, elapsed as u32)
        })();
        let elapsed = (host.clock)()
            .monotonic_ms
            .saturating_sub(start.monotonic_ms);
        host.governor
            .account((host.clock)(), elapsed, 0, elapsed, 0, None);
        // All synchronous computation is quiescent. Unknown durable outcome remains fenced.
        if result.is_err() {
            let _=self.store.db.execute("UPDATE job SET state='quarantined' WHERE digest=?1 AND state IN ('verified','admitted','started','running','cancelling')",[&p.digest]);
        }
        if !host.governor.release(&permit) {
            return Err(Quarantined);
        }
        result
    }
}
const ADVERT: &str = "kvalah/offload/capability/1";
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    cap: Capability,
    audience: String,
    challenge: String,
    expires: u64,
}
impl Capability {
    /// Informational challenge response. The Worker must independently admit each grant.
    pub fn announce(
        &self,
        key: &SignerId,
        audience: &PublicIdentity,
        challenge: &str,
        expires: u64,
    ) -> Result<Vec<u8>> {
        if !hex(challenge, 32)
            || !hex(&self.policy, 64)
            || *self != Self::cpu(self.policy.clone(), self.available)
            || expires > 9_007_199_254_740_991
        {
            return Err(Invalid);
        }
        key.sign(
            ADVERT,
            Offer {
                cap: self.clone(),
                audience: key_id(audience),
                challenge: challenge.into(),
                expires,
            },
        )
    }
    pub fn negotiate(
        wire: &[u8],
        worker: &PublicIdentity,
        origin: &PublicIdentity,
        challenge: &str,
        now: u64,
    ) -> Result<Self> {
        let a: Offer = verify(wire, worker, ADVERT)?;
        if !hex(challenge, 32)
            || a.challenge != challenge
            || a.audience != key_id(origin)
            || !a.cap.allowed()
        {
            return Err(Denied);
        }
        if a.expires <= now || a.expires - now > 30000 {
            return Err(Expired);
        }
        Ok(a.cap)
    }
}

#[cfg(test)]
mod tests;
