//! A closed queue of fixed-cost Qwen forwards. Only token ids for the
//! current operation cross the wire. The answer key stays at the origin.
use super::{
    Job, Link, Node, Pair, QWEN, Value, digest, ensure, hash, io, json, link, publish_once, reject,
    rounds::Journal,
};
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Mutex, time::Instant};
mod origin;
mod worker;
pub use origin::coordinate;
pub use worker::serve;

const TOKENIZER: &str = "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539";
const QUEUE: &str = "2725936481245734a11df52479aa9766635f0c511c67a6d497d2c82c707b72b6";
const DEADLINE: u64 = 180_000;
const LEASE: u64 = 60_000;
const OFFLINE: u64 = 30_000;
pub const COUNT: usize = 21;

impl Job {
    pub fn queue01(&self) -> bool {
        self.task.starts_with("queue01-")
    }
    pub fn queued_hosts(&self) -> io::Result<usize> {
        let n = match (self.task.as_str(), self.prompt.as_str()) {
            ("queue01-1", "queue01-pilot" | "queue01-ref" | "queue01-t0" | "queue01-t1") => 1,
            ("queue01-2r", "queue01-t2r") | ("queue01-2m", "queue01-t2m" | "queue01-recovery") => 2,
            ("queue01-3", "queue01-t3e" | "queue01-t3a" | "queue01-t3f") => 3,
            _ => return Err(reject("unsupported queue topology")),
        };
        ensure(
            self.seed == 39017
                && self.limit == 1
                && self.generation > 0
                && self.experiment.starts_with("queue01-")
                && self.experiment.len() > 8,
            "queue manifest",
        )?;
        Ok(n)
    }
    fn apple(&self, index: usize) -> bool {
        index == 2 || (index == 1 && self.task == "queue01-2m")
    }
    fn fault(&self, epoch: usize, slot: usize, id: usize) -> bool {
        // A two-peer recovery check is diagnostic only. It cannot produce
        // a three-peer throughput sample.
        epoch == 1
            && id == slot
            && matches!(
                (self.prompt.as_str(), slot),
                ("queue01-t3f", 2) | ("queue01-recovery", 1)
            )
    }
}
pub struct Fleet<'a> {
    pub dir: &'a Path,
    pub job: &'a Job,
    pub members: &'a [String],
    pub connect: &'a (dyn Fn(usize) -> io::Result<Pair> + Sync),
}
impl Fleet<'_> {
    fn contract(&self) -> io::Result<String> {
        self.job.validate()?;
        ensure(
            self.members.len() == self.job.queued_hosts()?,
            "wrong fleet",
        )?;
        digest(&json!([
            "queue01-v1",
            self.job,
            self.members,
            QWEN,
            TOKENIZER,
            QUEUE,
            DEADLINE,
            LEASE,
            OFFLINE
        ]))
    }
    fn link(&self, slot: usize) -> io::Result<Link> {
        let contract = self.contract()?;
        let socket = (self.connect)(slot)?;
        let mut l = Link::new(socket, contract, self.dir, QWEN, self.job.generation)?;
        l.bind(&json!(["queue01-v1", slot, self.members]))?;
        Ok(l)
    }
    fn live(&self) -> io::Result<()> {
        ensure(!self.dir.join("revoked").try_exists()?, "queue revoked")
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct Grant {
    version: u32,
    operation: String,
    generation: u64,
    slot: usize,
    epoch: usize,
    id: usize,
    parent: String,
    input: String,
    runtime: String,
    issued_ms: u64,
    lease_ms: u64,
    offline_ms: u64,
    rows: Vec<Vec<u32>>,
}
fn clock() -> io::Result<u64> {
    Ok(link::clock_ns()? / 1_000_000)
}
fn operation(plan: &str, epoch: usize, id: usize) -> io::Result<String> {
    digest(&json!(["queue01-unit", plan, epoch, id]))
}
fn rows_ok(rows: &[Vec<u32>]) -> bool {
    rows.len() == 8
        && rows
            .iter()
            .all(|v| (1..96).contains(&v.len()) && v.iter().all(|x| *x < 151936))
}
impl Grant {
    fn valid(&self, f: &Fleet<'_>, epoch: usize, slot: usize, runtime: &str) -> io::Result<()> {
        f.live()?;
        ensure(
            self.version == 1
                && self.generation == f.job.generation
                && self.slot == slot
                && self.epoch == epoch
                && epoch < 2
                && self.id < COUNT
                && self.operation == operation(&f.contract()?, epoch, self.id)?
                && self.parent == QWEN
                && self.runtime == runtime
                && self.lease_ms == LEASE
                && self.offline_ms
                    == if f.job.fault(epoch, slot, self.id) {
                        OFFLINE
                    } else {
                        0
                    }
                && rows_ok(&self.rows)
                && digest(&json!(self.rows))? == self.input
                && self.input == INPUTS[self.id],
            "invalid queue grant",
        )?;
        self.fresh(clock()?)
    }
    // Delivery can use the remainder of a lease. A new dispatch also
    // requires time for the bounded stage and teardown, before disconnect.
    fn dispatchable(&self, now: u64) -> io::Result<()> {
        self.fresh(now)?;
        let reserve = if self.offline_ms == 0 {
            25_000
        } else {
            OFFLINE
        };
        ensure(
            now >= self.issued_ms.saturating_sub(5_000)
                && now
                    .saturating_sub(self.issued_ms)
                    .saturating_add(5_000)
                    .saturating_add(reserve)
                    < self.lease_ms,
            "insufficient time for another dispatch",
        )
    }
    fn fresh(&self, now: u64) -> io::Result<()> {
        // Cross-host clock skew can only shorten an autonomous window.
        ensure(
            now.saturating_add(5000) >= self.issued_ms
                && now.saturating_sub(self.issued_ms).saturating_add(5000) < self.lease_ms,
            "expired grant",
        )
    }
}
fn start(f: &Fleet<'_>, local: &mut dyn Node, slot: usize) -> io::Result<Value> {
    f.live()?;
    let s = local.call(json!({"op":"start","role":"evaluate","cut":24}))?;
    ensure(
        s["dataset"] == QUEUE
            && s["model"] == QWEN
            && s["tokenizer"] == TOKENIZER
            && s["backend"] == if f.job.apple(slot) { "MLX" } else { "CUDA" }
            && s["runtime"].is_string()
            && s["device"].is_string(),
        "wrong queue adapter",
    )?;
    Ok(s)
}
fn runtime(start: &Value) -> io::Result<String> {
    digest(&json!([
        start["model"],
        start["tokenizer"],
        start["backend"],
        start["device"],
        start["runtime"],
        "queue01-fp16-v1"
    ]))
}
fn check_answer(g: &Grant, r: &Value) -> io::Result<()> {
    ensure(
        r["operation"] == g.operation
            && r["parent"] == g.parent
            && r["grant"] == digest(&json!(g))?
            && r["result"]["input"] == g.input
            && r["result"]["tokens"].as_array().is_some_and(|v| {
                v.len() == 8 && v.iter().all(|x| x.as_u64().is_some_and(|v| v < 151936))
            })
            && r["result"]["device_peak"].as_u64().is_some_and(|n| n > 0),
        "invalid packet receipt",
    )
}
fn commit(db: &mut Journal, g: &Grant, r: &Value) -> io::Result<bool> {
    check_answer(g, r)?;
    if let Some(old) = db.read(&g.operation, &g.parent)? {
        ensure(old == *r, "conflicting duplicate")?;
        return Ok(false);
    }
    db.commit(&g.operation, &g.parent, r)?;
    Ok(true)
}
fn ack(g: &Grant, r: &Value) -> io::Result<Value> {
    Ok(json!({"ack":g.operation,"digest":digest(r)?}))
}
fn read(dir: &Path, key: &str) -> io::Result<Option<Value>> {
    kvalah_storage::Directory::open(dir)
        .and_then(|d| d.read(key, 16384))
        .map_err(io::Error::other)?
        .map(|b| serde_json::from_slice(&b).map_err(io::Error::from))
        .transpose()
}

const INPUTS: [&str; COUNT] = [
    "4b7ea226fcc5de5a221f770bde4d99bb3867c7c3546b0a399adac54cfbb797fb",
    "7473586bd895e738fadda12260e9c27f8f48d76f0962df73ccb88e2637807262",
    "0e3d687ccd6f0cc8fecd0a9994204df1ad14836289164db7d56cd8cd38431c20",
    "b0ac8e11ebba0a498236dac8c34fd343d38b4e0fb9812f4a9abde039b5200b3c",
    "65dafec57d1854dc805d7dd3d92b3cd624955a767dea8ce5ec077b82c1b70340",
    "78bc48a91ad4d1c1c1fb160c8d6a1b25732c4f9bb180b362c7111bccb7e181c6",
    "f6f628af397a044a4cf0d24cce5bf57ec906989838dd330529f180f93e58b8b9",
    "843d2bcc2e32246fcb6596be4f092602fa0902ce1c8fdfbb6c4ef1e6250ddefd",
    "d30c71b7d7a645ae793dddf5b9beeb99a1c87c227184ce7788bbd04829b3cb6f",
    "626f40585ed031d4454d3502bab042a057e9263a97287def4616e83d9ef47aa4",
    "7ece5b3cdb45ba0586e2d7f0b9d5913795b595eaa902a40e5ba70e92528b4cd2",
    "db8061ac4c216301a9f1640a77a719d8fb7a8c059a5a126255f34bb15384ef6d",
    "eb9b85d1d6f185f1c142dd048c5fa283c0dee90c227ffab749933274fc5531ab",
    "c4daf316e9d60d141f6e22e54997abd21ed57aa122da5b6a46d7c6b1234f8a9e",
    "498426f09ec6669ab7dd9dd94792751152fd1567ef2be1a9029636f550f36fd1",
    "69fed8fdee5d018c76b7842430fc4656d845b7897c2d8837f21612356cacb342",
    "53f1163277eac2d27fd72a29c4208d2e12b7ea1b6997d31a761535eaf5952147",
    "b1af3f70648e3118bd0b235994b659db70b7d19584185738f9042f866b1b11c8",
    "36050080743c8e1799185382c401104dd1930eb669fb8991d42567d20a7ce839",
    "42f33d9c1028bd4ea372e48867d7de159f502060e07b323b8ad882b5567fc605",
    "f44bfa83b684959d1fb7585922957a8ad8bb3bb94f7735327c88258c40f8b3ba",
];

#[cfg(test)]
mod tests;
