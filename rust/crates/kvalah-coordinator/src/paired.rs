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
mod link;
mod placement;
mod rounds;
use link::Link;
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
            "cohort-1" | "cohort-2" | "cohort-3" => "cohort",
            "generate" => "ministral",
            "quality" | "local-quality" => "routing",
            _ => "qwen",
        }
    }
    pub fn validate(&self) -> io::Result<()> {
        ensure(
            matches!(
                self.task.as_str(),
                "generate"
                    | "diagnostic"
                    | "train"
                    | "parallel"
                    | "single"
                    | "quality"
                    | "local-quality"
                    | "reason"
                    | "bulk"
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
            "generate" | "diagnostic" => "suffix",
            _ => "train",
        }
    }
    pub fn single(&self) -> bool {
        matches!(
            self.task.as_str(),
            "single" | "local-quality" | "reason" | "cohort-1"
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
        "generate" | "diagnostic" => generate(dir, job, local, &mut link, &plan)?,
        "bulk" => bulk::run(dir, &mut link)?,
        _ => rounds::train(dir, job, local, Some(&mut link), &json!([a, b]))?,
    };
    link.call(json!({"op":"finish"}))?;
    result["elapsed_ms"] = json!(start.elapsed().as_millis());
    result["tls_bytes"] = json!(link.traffic());
    result["placement"] = plan;
    Ok(result)
}
fn generate(
    dir: &Path,
    job: &Job,
    head: &mut dyn Node,
    tail: &mut Link,
    plan: &Value,
) -> io::Result<Value> {
    let cut = num(plan, "cut")?;
    let large = job.model() == "ministral";
    let width = if large { 3072 } else { 896 };
    let (layers, kv, eos) = if large {
        (26, 4096, 2)
    } else {
        (24, 512, 151645)
    };
    let t = Instant::now();
    let (prefix, suffix) = std::thread::scope(|s| {
        let task = s.spawn(|| tail.call(json!({"op":"start","role":"suffix","cut":cut})));
        let prefix = head.call(json!({"op":"start","role":"prefix","cut":cut}))?;
        Ok::<_, io::Error>((prefix, task.join().map_err(|_| reject("worker failed"))??))
    })?;
    verify_inventory(&prefix, large, 0, cut)?;
    verify_inventory(&suffix, large, cut, layers)?;
    let loaded = t.elapsed().as_millis();
    save(dir, "prefix.json", &prefix)?;
    save(dir, "suffix.json", &suffix)?;
    let mut runs = Vec::new();
    for index in 0..2 {
        let diagnostic = !large && index == 0;
        let clock = Instant::now();
        let encoded = head.call(json!({"op":"encode","text":job.prompt}))?;
        let mut ids = encoded["ids"].clone();
        let mut offset = 0;
        let mut items = Vec::new();
        let mut answer = String::new();
        let mut tokens = Vec::new();
        let initial = tail.traffic();
        for step in 0..job.limit {
            let count = ids.as_array().ok_or_else(|| reject("missing input"))?.len() as u64;
            let at = Instant::now();
            let h = head.call(json!({"op":"decode","offset":offset,"count":count,"ids":ids}))?;
            let front = at.elapsed().as_micros();
            let activation = decode(&h["hidden"])?;
            ensure(
                activation.len() as u64 == count * width * 2 && h["sha"] == hash(&activation),
                "bad activation",
            )?;
            let bytes = tail.traffic();
            let before = Instant::now();
            let mut out = tail.call(
                json!({"op":"decode","offset":offset,"count":count,"width":width,
     "hidden":h["hidden"],"sha":h["sha"],"diagnostic":diagnostic}),
            )?;
            let rear = before.elapsed().as_micros();
            let after = tail.traffic();
            offset += count;
            ensure(
                h["offset"] == offset
                    && out["offset"] == offset
                    && h["kv_bytes"] == offset * cut * kv
                    && out["kv_bytes"] == offset * (layers - cut) * kv,
                "cache length or ownership",
            )?;
            let token = num(&out, "token")?;
            ensure(token < if large { 131072 } else { 151936 }, "invalid token")?;
            tokens.push(token);
            answer = string(&out, "decoded")?.to_owned();
            if diagnostic {
                let logits = decode(&out["logits"])?;
                ensure(logits.len() == 607744, "diagnostic logits")?;
                std::fs::write(dir.join(format!("logits-{step}.bin")), logits)?;
                out.as_object_mut().unwrap().remove("logits");
            } else {
                ensure(out.get("logits").is_none(), "unexpected diagnostic data")?
            }
            items.push(json!({"step":step,"elapsed_us":clock.elapsed().as_micros(),"prefix_us":front,"peer_us":rear,
    "prefix":h["_sample"],"prefix_kv":h["kv_bytes"],"activation":h["sha"],"activation_bytes":activation.len(),
    "tls":[after.0-bytes.0,after.1-bytes.1],"suffix":out}));
            save(
                dir,
                "stream.json",
                &json!({"index":index,"answer":answer,"tokens":tokens,"ttft_us":items[0]["elapsed_us"],"elapsed_us":clock.elapsed().as_micros()}),
            )?;
            ids = json!([token]);
            if token == eos {
                break;
            }
        }
        let elapsed = clock.elapsed().as_micros();
        let end = tail.traffic();
        for node in [&mut *head, &mut *tail as &mut dyn Node] {
            let cleared = node.call(json!({"op":"clear"}))?;
            ensure(
                cleared["offset"] == 0 && cleared["kv_bytes"] == 0,
                "KV release",
            )?;
        }
        runs.push(
            json!({"diagnostic":diagnostic,"input":encoded,"tokens":tokens,"answer":answer,
    "items":items,"elapsed_us":elapsed,"tls":[end.0-initial.0,end.1-initial.1]}),
        );
        save(dir, "decoding.json", &json!(runs))?;
    }
    head.call(json!({"op":"stop"}))?;
    tail.call(json!({"op":"stop"}))?;
    ensure(runs[0]["tokens"] == runs[1]["tokens"], "greedy divergence")?;
    Ok(json!({"load_ms":loaded,"runs":runs}))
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
