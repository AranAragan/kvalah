//! Explicit one-coordinator, one-worker enrollment. The two local job contracts must
//! agree before either node can reserve a GPU. No script, file name, address or
//! interpreter from a peer is ever passed to a subprocess.
use base64::{Engine, engine::general_purpose::STANDARD};
use kvalah_transport::duplex::Pair;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io, path::Path, time::Instant};
mod bulk;
pub mod cohort;
pub mod engine01;
mod link;
mod pipeline;
mod placement;
pub mod queue01;
mod rounds;
use link::Link;
pub use placement::mlx_suffix_bytes;
use placement::{place, verify_inventory};
const QWEN: &str = "fdf756fa7fcbe7404d5c60e26bff1a0c8b8aa1f72ced49e7dd0210fe288fb7fe";
const MINISTRAL: &str = "7829dcf0040e34f1172b401563fcbb27cc3c5a0244ef01e6af18b7a64d63a81e";

fn reject(reason: &str) -> io::Error {
    io::Error::other(reason)
}
fn ensure(ok: bool, reason: &str) -> io::Result<()> {
    if ok { Ok(()) } else { Err(reject(reason)) }
}
fn hash(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}
fn digest(v: &Value) -> io::Result<String> {
    Ok(hash(&serde_json::to_vec(v)?))
}
fn num(v: &Value, k: &str) -> io::Result<u64> {
    v[k].as_u64().ok_or_else(|| reject("missing integer"))
}
fn string<'a>(v: &'a Value, k: &str) -> io::Result<&'a str> {
    v[k].as_str().ok_or_else(|| reject("missing string"))
}
fn decode(v: &Value) -> io::Result<Vec<u8>> {
    STANDARD
        .decode(v.as_str().ok_or_else(|| reject("missing bytes"))?)
        .map_err(|_| reject("invalid bytes"))
}
fn publish_once(dir: &Path, name: &str, value: &Value) -> io::Result<()> {
    let directory = kvalah_storage::Directory::open(dir).map_err(io::Error::other)?;
    let bytes = serde_json::to_vec(value)?;
    if let Some(existing) = directory.read(name, 16384).map_err(io::Error::other)? {
        return ensure(existing == bytes, "conflicting durable receipt");
    }
    directory.create(name, &bytes).map_err(io::Error::other)
}
fn save(dir: &Path, name: &str, v: &Value) -> io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(dir.join(name))?;
    file.write_all(&serde_json::to_vec(v)?)?;
    file.sync_all()
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub task: String,
    pub seed: u64,
    pub generation: u64,
    pub experiment: String,
    pub prompt: String,
    pub limit: u64,
}
impl Job {
    pub fn model(&self) -> &'static str {
        match self.task.as_str() {
            "queue01-1" | "queue01-2r" | "queue01-2m" | "queue01-3" | "engine01-1"
            | "engine01-2m" | "engine01-3" | "cohort-1" | "cohort-2" | "cohort-3" => "cohort",
            "generate" | "diagnostic-3b" | "sample-3b" | "isolate-3b" => "ministral",
            "quality" | "local-quality" => "routing",
            _ => "qwen",
        }
    }
    /// The bilingual lab uses a closed contract, with no arbitrary datasets or roles.
    pub fn ticket_trial(&self) -> bool {
        self.experiment.starts_with("route-043-")
    }
    pub fn validate(&self) -> io::Result<()> {
        if self.task.starts_with("queue")
            || self.experiment.starts_with("queue01-")
            || self.prompt.starts_with("queue01-")
        {
            self.queued_hosts()?;
        }
        if self.task.starts_with("engine")
            || self.experiment.starts_with("engine01-")
            || self.prompt.starts_with("engine01-")
        {
            engine01::Plan::parse(self)?;
        }
        if self.ticket_trial() {
            ensure(
                self.seed == 39017
                    && self.limit == 1
                    && matches!(
                        (self.task.as_str(), self.prompt.as_str()),
                        ("cohort-1", "perf-A-4") | ("cohort-3", "perf-B-4")
                    ),
                "invalid ticket trial",
            )?;
        }
        if self.task == "isolate-3b" {
            pipeline::prompts(self)?;
        }
        ensure(
            matches!(
                self.task.as_str(),
                "generate"
                    | "diagnostic"
                    | "diagnostic-3b"
                    | "sample-3b"
                    | "isolate-3b"
                    | "train"
                    | "parallel"
                    | "single"
                    | "quality"
                    | "local-quality"
                    | "reason"
                    | "bulk"
                    | "queue01-1"
                    | "queue01-2r"
                    | "queue01-2m"
                    | "queue01-3"
                    | "engine01-1"
                    | "engine01-2m"
                    | "engine01-3"
                    | "cohort-1"
                    | "cohort-2"
                    | "cohort-3"
            ) && (self.model() != "cohort"
                || self.seed.saturating_add(self.limit) <= 39020 && self.limit <= 3)
                && (39017..=39019).contains(&self.seed)
                && (self.seed == 39017 || matches!(self.model(), "routing" | "cohort"))
                && self.generation > 0
                && (1..=64).contains(&self.limit)
                && (1..=48).contains(&self.experiment.len())
                && self
                    .experiment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !self.prompt.is_empty()
                && self.prompt.len() <= 512,
            "invalid local job",
        )
    }
    fn remote_role(&self) -> &'static str {
        match self.task.as_str() {
            "bulk" => "none",
            "generate" | "diagnostic" | "diagnostic-3b" | "sample-3b" | "isolate-3b" => "suffix",
            _ => "train",
        }
    }
    pub fn single(&self) -> bool {
        matches!(
            self.task.as_str(),
            "single" | "local-quality" | "reason" | "cohort-1" | "engine01-1"
        )
    }
}
pub trait Node: Send {
    fn call(&mut self, request: Value) -> io::Result<Value>;
}

pub fn run(
    dir: &Path,
    job: &Job,
    local: &mut dyn Node,
    cap: Value,
    connection: Option<(Pair, bool)>,
) -> io::Result<Value> {
    job.validate()?;
    ensure(job.model() != "cohort", "cohort contract required")?;
    let start = Instant::now();
    let model = if job.model() == "ministral" {
        MINISTRAL
    } else {
        QWEN
    };
    let mut authorized = serde_json::to_value(job)?;
    // Only the coordinator sees a custom chat prompt. Authorization still binds
    // the exact enrolled model, generation, task, session limit and placement.
    if job.task == "generate" {
        authorized["prompt"] = Value::Null;
    }
    let contract = digest(&json!({"job":authorized,"model":model,"protocol":1}))?;
    if job.single() {
        ensure(connection.is_none(), "unexpected peer")?;
        if job.task == "reason" {
            return propose(local, job);
        }
        return rounds::train(dir, job, local, None, &cap);
    }
    let (pair, coordinator) = connection.ok_or_else(|| reject("missing enrolled peer"))?;
    let mut link = Link::new(pair, contract, dir, model, job.generation)?;
    let other = link::exchange(&mut link, coordinator, &cap)?;
    ensure(
        cap["identity"] == other["expected"]
            && other["identity"] == cap["expected"]
            && cap["identity"] != other["identity"],
        "device enrollment mismatch",
    )?;
    let (a, b) = if coordinator {
        (&cap, &other)
    } else {
        (&other, &cap)
    };
    let plan = place(job, a, b)?;
    save(dir, "placement.json", &plan)?;
    if !coordinator {
        return link.serve(local, &plan, job, dir);
    }
    link.bind(&plan)?;
    let mut result = match job.task.as_str() {
        _ if job.remote_role() == "suffix" => {
            pipeline::generate(dir, job, local, &mut link, &plan)?
        }
        "bulk" => bulk::run(dir, &mut link)?,
        _ => rounds::train(dir, job, local, Some(&mut link), &json!([a, b]))?,
    };
    link.call(json!({"op":"finish"}))?;
    result["elapsed_ms"] = json!(start.elapsed().as_millis());
    result["tls_bytes"] = json!(link.traffic());
    result["placement"] = plan;
    Ok(result)
}

/// Generate a typed hypothesis only. This module cannot open a workspace.
fn propose(node: &mut dyn Node, job: &Job) -> io::Result<Value> {
    let hello = node.call(json!({"op":"start","role":"reference","cut":24}))?;
    verify_inventory(&hello, false, 0, 24)?;
    ensure(
        job.prompt.len() <= 200 && job.prompt.is_ascii(),
        "question length",
    )?;
    let prompt = format!(
        "Convert the request to the exact format: operation IDs field at revision. Drop the word for. Do not explain.\nRequest: sum weight for A-6,A-8 at 1\nCommand: sum A-6,A-8 weight at 1\nRequest: {}\nCommand:",
        job.prompt
    );
    let q = node.call(json!({"op":"encode","text":prompt}))?;
    let mut ids = q["ids"].clone();
    let mut offset = 0;
    let mut out = String::new();
    let mut tokens = vec![];
    for _ in 0..job.limit {
        let count = ids.as_array().ok_or_else(|| reject("tokens"))?.len();
        let r = node.call(json!({"op":"decode","offset":offset,"count":count,"ids":ids}))?;
        let id = num(&r, "token")?;
        tokens.push(id);
        offset += count;
        if id == 151645 {
            break;
        }
        out = string(&r, "decoded")?.to_owned();
        ids = json!([id]);
    }
    node.call(json!({"op":"stop"}))?;
    ensure(tokens.last() == Some(&151645), "incomplete proposal")?;
    Ok(json!({"question":job.prompt,"hypothesis":out.trim(),"tokens":tokens,"model":QWEN}))
}
