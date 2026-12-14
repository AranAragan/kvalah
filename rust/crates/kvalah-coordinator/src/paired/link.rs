//! Lockstep binary records. Exactly one outstanding operation and no unbounded queues.
//! TLS authenticates the peer and binds a fresh Ed25519 receipt key per connection.
use super::*;
use kvalah_transport::duplex::Pair;
use ring::signature::{self, Ed25519KeyPair, KeyPair};
use std::{
    fs::File,
    io::{Read, Write},
    path::PathBuf,
};

const META: usize = 192 << 10;
const BODY: usize = 2 << 20;
const MAGIC: &[u8; 4] = b"KP40";

pub(super) struct Link {
    socket: Pair,
    binding: String,
    contract: String,
    model: String,
    generation: u64,
    placement: String,
    seq: u64,
    signer: Ed25519KeyPair,
    peer: Option<[u8; 32]>,
    trace: File,
    spans: File,
    epoch: Instant,
    revoked: PathBuf,
}
fn bad<T>(_: T) -> io::Error {
    reject("invalid signature")
}
fn lengths(prefix: [u8; 12]) -> io::Result<(usize, usize)> {
    let m = u32::from_be_bytes(prefix[4..8].try_into().unwrap()) as usize;
    let b = u32::from_be_bytes(prefix[8..12].try_into().unwrap()) as usize;
    ensure(
        &prefix[..4] == MAGIC && m > 0 && m <= META && b <= BODY,
        "record bounds",
    )?;
    Ok((m, b))
}

impl Link {
    pub(super) fn new(
        socket: Pair,
        contract: String,
        dir: &Path,
        model: &str,
        generation: u64,
    ) -> io::Result<Self> {
        let binding = hash(&socket.binding());
        let key = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).map_err(bad)?;
        let signer = Ed25519KeyPair::from_pkcs8(key.as_ref()).map_err(bad)?;
        let trace = File::create_new(dir.join(format!("frames-{binding}.ndjson")))?;
        let spans = File::create_new(dir.join(format!("transfer-{binding}.jsonl")))?;
        Ok(Self {
            spans,
            epoch: Instant::now(),
            socket,
            binding,
            contract,
            model: model.to_owned(),
            generation,
            placement: String::new(),
            seq: 0,
            signer,
            peer: None,
            trace,
            revoked: dir.join("revoked"),
        })
    }
    pub(super) fn bind(&mut self, plan: &Value) -> io::Result<()> {
        self.placement = digest(plan)?;
        Ok(())
    }
    pub(super) fn traffic(&self) -> (u64, u64) {
        self.socket.traffic()
    }
    fn check(&self) -> io::Result<()> {
        ensure(
            !self.revoked.try_exists()? && self.seq < 20000,
            "revoked or exhausted",
        )
    }
    fn log(&mut self, key: &[u8], sig: &[u8], meta: &[u8]) -> io::Result<()> {
        writeln!(
            self.trace,
            "{}",
            json!({"key":STANDARD.encode(key),"signature":STANDARD.encode(sig),"metadata":STANDARD.encode(meta)})
        )?;
        self.seq += 1;
        Ok(())
    }
    pub(super) fn send(&mut self, mut msg: Value) -> io::Result<()> {
        self.check()?;
        let begin = self.epoch.elapsed().as_micros();
        let mut body = vec![];
        let mut field = "";
        for k in ["hidden", "logits", "b", "chunk", "delta"] {
            if msg.get(k).is_some_and(|v| !v.is_null()) {
                ensure(field.is_empty(), "ambiguous payload")?;
                body = decode(&msg[k])?;
                field = k;
                msg.as_object_mut().unwrap().remove(k);
            }
        }
        let (dtype, shape) = match field {
            "hidden" => ("fp16", json!([1, num(&msg, "count")?, num(&msg, "width")?])),
            "logits" => ("fp32", json!([body.len() / 4])),
            "delta" => ("fp32", json!([4, 896, 8])),
            "b" => ("fp32", json!([896, 4])),
            _ => ("bytes", json!([body.len()])),
        };
        let raw = serde_json::to_vec(
            &json!({"session":self.binding,"contract":self.contract,"model":self.model,"generation":self.generation,
    "placement":self.placement,"sequence":self.seq,"operation":self.seq/2,"field":field,
    "shape":shape,"dtype":dtype,"bytes":body.len(),"hash":hash(&body),"message":msg}),
        )?;
        ensure(raw.len() <= META && body.len() <= BODY, "frame too large")?;
        let prepared = self.epoch.elapsed().as_micros();
        let sig = self.signer.sign(&raw);
        let signed = self.epoch.elapsed().as_micros();
        let key = self.signer.public_key().as_ref().to_vec();
        let mut header = MAGIC.to_vec();
        header.extend_from_slice(&(raw.len() as u32).to_be_bytes());
        header.extend_from_slice(&(body.len() as u32).to_be_bytes());
        header.extend_from_slice(&key);
        header.extend_from_slice(sig.as_ref());
        header.extend_from_slice(&raw);
        let writing = self.epoch.elapsed().as_micros();
        self.socket.write_all(&header)?;
        self.socket.write_all(&body)?;
        self.socket.flush()?;
        let flushed = self.epoch.elapsed().as_micros();
        let traffic = self.traffic();
        writeln!(
            self.spans,
            "{}",
            json!({"sequence":self.seq,"op":"send","us":[begin,prepared,signed,writing,flushed],"payload":body.len(),"header":header.len(),"traffic":traffic})
        )?;
        self.log(&key, sig.as_ref(), &raw)
    }
    pub(super) fn receive(&mut self) -> io::Result<Value> {
        self.check()?;
        let begin = self.epoch.elapsed().as_micros();
        let mut header = [0; 12];
        self.socket.read_exact(&mut header)?;
        let prefix = self.epoch.elapsed().as_micros();
        let (m, n) = lengths(header)?;
        let (mut key, mut sig, mut raw, mut body) = ([0; 32], [0; 64], vec![0; m], vec![0; n]);
        self.socket.read_exact(&mut key)?;
        self.socket.read_exact(&mut sig)?;
        self.socket.read_exact(&mut raw)?;
        let metadata = self.epoch.elapsed().as_micros();
        ensure(key == *self.peer.get_or_insert(key), "changed session key")?;
        signature::UnparsedPublicKey::new(&signature::ED25519, key)
            .verify(&raw, &sig)
            .map_err(bad)?;
        let verified = self.epoch.elapsed().as_micros();
        let mut v: Value = serde_json::from_slice(&raw)?;
        ensure(
            v["session"] == self.binding
                && v["contract"] == self.contract
                && v["model"] == self.model
                && v["generation"] == self.generation
                && v["sequence"] == self.seq
                && v["operation"] == self.seq / 2
                && v["placement"] == self.placement
                && v["bytes"] == n,
            "stale or incompatible frame",
        )?;
        let parsed = self.epoch.elapsed().as_micros();
        self.socket.read_exact(&mut body)?;
        let received = self.epoch.elapsed().as_micros();
        self.check()?;
        ensure(v["hash"] == hash(&body), "corrupt body")?;
        let mut msg = v["message"].take();
        ensure(
            msg.is_object()
                && ["hidden", "logits", "b", "chunk", "delta"]
                    .iter()
                    .all(|k| msg[*k].is_null()),
            "ambiguous encoding",
        )?;
        let field = string(&v, "field")?;
        match field {
            "hidden" => {
                let count = num(&msg, "count")?;
                let width = num(&msg, "width")?;
                ensure(
                    (1..=128).contains(&count)
                        && matches!(width, 896 | 3072)
                        && n as u64 == count * width * 2
                        && v["shape"] == json!([1, count, width])
                        && v["dtype"] == "fp16"
                        && msg["sha"] == v["hash"],
                    "activation shape",
                )?;
            }
            "logits" => ensure(
                matches!(n, 607744 | 524288)
                    && v["shape"] == json!([n / 4])
                    && v["dtype"] == "fp32",
                "logit shape",
            )?,
            "delta" => ensure(
                n == 4 * 896 * 8 * 4 && v["shape"] == json!([4, 896, 8]) && v["dtype"] == "fp32",
                "cohort shape",
            )?,
            "b" => ensure(
                n == 896 * 4 * 4 && v["shape"] == json!([896, 4]) && v["dtype"] == "fp32",
                "adapter shape",
            )?,
            "chunk" if n == 1 << 20 => (),
            "" if n == 0 => (),
            _ => return Err(reject("unsupported body")),
        }
        if !field.is_empty() {
            msg[field] = Value::String(STANDARD.encode(body));
        }
        let checked = self.epoch.elapsed().as_micros();
        let traffic = self.traffic();
        writeln!(
            self.spans,
            "{}",
            json!({"sequence":self.seq,"op":"receive","us":[begin,prefix,metadata,verified,parsed,received,checked],"payload":n,"header":m+108,"traffic":traffic})
        )?;
        self.log(&key, &sig, &raw)?;
        Ok(msg)
    }
    pub(super) fn serve(
        &mut self,
        stage: &mut dyn Node,
        plan: &Value,
        job: &Job,
        dir: &Path,
    ) -> io::Result<Value> {
        self.bind(plan)?;
        let mut progress = Progress::default();
        loop {
            let req = self.receive()?;
            let name = string(&req, "op")?.to_owned();
            let op = name.as_str();
            let done = op == "finish";
            let commit = if op == "bulk" && req["action"] == "commit" {
                Some(num(&req, "mib")?)
            } else {
                None
            };
            progress.check(job, &req, dir)?;
            if op == "decode" && job.remote_role() == "suffix" {
                pipeline::validate_rotary(&req, plan)?;
            }
            let result = match op {
                "clock" => Ok(json!({"time_ns":clock_ns()?})),
                "ack" if job.remote_role() == "train" => super::rounds::ack(dir, &req),
                "finish" => stage.call(json!({"op":"stop"})),
                "bulk" if job.task == "bulk" => super::bulk::receive(dir, &req),
                "start" if req["cut"] == plan["cut"] && req["role"] == job.remote_role() => {
                    stage.call(req)
                }
                "decode" | "clear" if job.remote_role() == "suffix" => stage.call(req),
                "init" | "step" | "update" | "reset_round" if job.remote_role() == "train" => {
                    stage.call(req)
                }
                "stop" => stage.call(req),
                _ => Err(reject("operation outside enrollment")),
            };
            match result {
                Ok(res) => {
                    if op == "update" {
                        let submission = string(&res, "digest")?;
                        ensure(
                            submission.len() == 64
                                && submission.bytes().all(|b| b.is_ascii_hexdigit()),
                            "invalid submission",
                        )?;
                        let key = format!("prepared-{}-{submission}.json", progress.index);
                        let entry = json!({"submission":submission,"round":progress.index,"round_id":res["round_id"],"parent":res["parent"],"operation":progress.operation});
                        publish_once(dir, &key, &entry)?;
                    }
                    if let Some(size) = commit
                        && res["committed"] == true
                    {
                        progress.artifacts.insert(size);
                    }
                    progress.applied(op, &res, job)?;
                    self.send(res)?;
                }
                Err(e) => {
                    let _ = self.send(json!({"error":"stage stopped"}));
                    return Err(e);
                }
            }
            if done {
                return Ok(json!({"completed":true,"tls_bytes":self.traffic()}));
            }
        }
    }
}
impl Node for Link {
    fn call(&mut self, request: Value) -> io::Result<Value> {
        self.send(request)?;
        let reply = self.receive()?;
        ensure(reply.get("error").is_none(), "peer rejected command")?;
        Ok(reply)
    }
}
pub(super) fn exchange(link: &mut Link, coordinator: bool, cap: &Value) -> io::Result<Value> {
    if coordinator {
        link.call(cap.clone())
    } else {
        let remote = link.receive()?;
        link.send(cap.clone())?;
        Ok(remote)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_oversized_before_allocation() {
        let mut h = *b"KP40\0\0\0\x01\0\0\0\0";
        assert_eq!(lengths(h).unwrap(), (1, 0));
        h[8] = 1;
        assert!(lengths(h).is_err());
        h[8] = 0;
        h[4] = 1;
        assert!(lengths(h).is_err());
    }
}

pub(super) fn clock_ns() -> io::Result<u64> {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| reject("clock"))?;
    n.as_nanos()
        .try_into()
        .map_err(|_| reject("clock overflow"))
}
#[derive(Default)]
struct Progress {
    started: bool,
    stopped: bool,
    index: u64,
    steps: u64,
    inference: pipeline::Window,
    initialized: bool,
    updated: bool,
    clocks: u32,
    artifacts: std::collections::BTreeSet<u64>,
    operation: String,
}
impl Progress {
    fn check(&mut self, job: &Job, request: &Value, dir: &Path) -> io::Result<()> {
        let op = string(request, "op")?;
        if op == "init" {
            let id = string(request, "operation")?;
            ensure(
                id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid operation",
            )?;
            self.operation = id.to_owned();
        }
        if job.task == "bulk" {
            return ensure(
                op == "bulk" || (op == "finish" && self.artifacts.len() == 4),
                "unexpected bulk operation",
            );
        }
        let training = job.remote_role() == "train";
        let live = self.started && !self.stopped && self.index < 2;
        let ok = match op {
            "start" => !self.started && request["role"] == job.remote_role(),
            "finish" => self.stopped,
            "stop" => self.started && !self.stopped && self.index == 2,
            "decode" | "clear" if live && !training => return self.inference.check(job, request),
            "reset_round" => live && training && !self.initialized && !self.updated,
            "init" => {
                live && training
                    && !self.initialized
                    && !self.updated
                    && request["round"] == self.index
                    && request["shard"] == 1
            }
            "step" => {
                live && training
                    && self.initialized
                    && self.steps < 12
                    && request["step"] == self.steps
            }
            "update" => live && training && self.initialized && self.steps == 12 && !self.updated,
            "ack" if live && training && request["round"] == self.index => {
                let id = string(request, "operation")?;
                let authorized = id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit());
                let sub = string(request, "submission")?;
                ensure(
                    sub.len() == 64 && sub.bytes().all(|b| b.is_ascii_hexdigit()),
                    "invalid ACK digest",
                )?;
                let data = std::fs::read(dir.join(format!("prepared-{}-{sub}.json", self.index)))?;
                let prepared: Value = serde_json::from_slice(&data)?;
                authorized
                    && (self.updated || !self.initialized)
                    && prepared["operation"] == id
                    && prepared["submission"] == sub
                    && prepared["round"] == self.index
            }
            "clock" => {
                self.clocks += 1;
                training && self.clocks <= 48
            }
            _ => false,
        };
        ensure(ok, "request outside enrolled round or decode window")
    }
    fn applied(&mut self, op: &str, res: &Value, job: &Job) -> io::Result<()> {
        match op {
            "start" => self.started = true,
            "stop" => self.stopped = true,
            "init" => self.initialized = true,
            "step" => self.steps += 1,
            "update" => self.updated = true,
            "decode" => return self.inference.applied(op, res, job),
            "ack" | "clear" => {
                if op == "clear" {
                    self.inference.applied(op, res, job)?;
                }
                self.index += 1;
                self.steps = 0;
                self.initialized = false;
                self.updated = false;
            }
            _ => (),
        }
        Ok(())
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;
    fn demo() -> Job {
        Job {
            task: "generate".into(),
            seed: 39017,
            generation: 7,
            experiment: "profile".into(),
            prompt: "short request".into(),
            limit: 2,
        }
    }
    #[test]
    fn peer_requires_a_complete_enrolled_history() {
        let mut p = Progress::default();
        let job = demo();
        let dir = Path::new(".");
        let done = json!({"op":"finish"});
        let id = "a".repeat(64);
        let first = json!({"op":"decode","slot":0,"cache_id":id,"width":3072,"offset":0,
            "sampling":"greedy","diagnostic":false,"count":2});
        let clear = json!({"op":"clear","slot":0,"cache_id":id});
        assert!(p.check(&job, &first, dir).is_err());
        assert!(p.check(&job, &done, dir).is_err());
        p.applied("start", &Value::Null, &job).unwrap();
        let mut forbidden = first.clone();
        forbidden["diagnostic"] = json!(true);
        assert!(p.check(&job, &forbidden, dir).is_err());
        p.check(&job, &first, dir).unwrap();
        p.applied(
            "decode",
            &json!({"slot":0,"cache_id":id,"offset":2,"token":8}),
            &job,
        )
        .unwrap();
        assert!(p.check(&job, &first, dir).is_err());
        assert!(p.check(&job, &clear, dir).is_err());
        let next = json!({"op":"decode","slot":0,"cache_id":id,"width":3072,"offset":2,
            "sampling":"greedy","diagnostic":false,"count":1});
        p.check(&job, &next, dir).unwrap();
        p.applied(
            "decode",
            &json!({"slot":0,"cache_id":id,"offset":3,"token":2}),
            &job,
        )
        .unwrap();
        assert!(
            p.check(
                &job,
                &json!({"op":"decode","width":3072,"offset":3,"diagnostic":false,"count":1}),
                dir
            )
            .is_err()
        );
        p.check(&job, &clear, dir).unwrap();
        p.applied(
            "clear",
            &json!({"slot":0,"cache_id":id,"offset":0,"kv_bytes":0}),
            &job,
        )
        .unwrap();
        assert!(p.check(&job, &done, dir).is_err());
    }
    #[test]
    fn lost_ack_requires_a_prepared_record() {
        let mut p = Progress {
            started: true,
            ..Default::default()
        };
        let job = Job {
            task: "train".into(),
            ..demo()
        };
        let tmp = tempfile::tempdir().unwrap();
        let id = "a".repeat(64);
        let sub = "b".repeat(64);
        let q = json!({"op":"ack","operation":id,"submission":sub,"round":0});
        assert!(p.check(&job, &q, tmp.path()).is_err());
        save(tmp.path(), &format!("prepared-0-{sub}.json"), &q).unwrap();
        p.check(&job, &q, tmp.path()).unwrap();
        p.applied("ack", &q, &job).unwrap();
        assert!(p.check(&job, &q, tmp.path()).is_err());
        assert!(
            p.check(&job, &json!({"op":"step","step":0}), tmp.path())
                .is_err()
        );
    }
}
