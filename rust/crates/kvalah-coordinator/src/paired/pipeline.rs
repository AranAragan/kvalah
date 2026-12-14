//! Bound the two-stage decoder to enrolled roles, a placement and a pair
//! of fresh stage sessions. Only an explicit diagnostic pass returns logits.
use super::*;
mod window;
pub(super) use window::Window;

struct Dimensions {
    width: u64,
    layers: u64,
    kv: u64,
    vocab: u64,
    eos: u64,
}
fn dimensions(job: &Job) -> Dimensions {
    if job.model() == "ministral" {
        Dimensions {
            width: 3072,
            layers: 26,
            kv: 4096,
            vocab: 131072,
            eos: 2,
        }
    } else {
        Dimensions {
            width: 896,
            layers: 24,
            kv: 512,
            vocab: 151936,
            eos: 151645,
        }
    }
}

pub(super) fn prompts(job: &Job) -> io::Result<[&str; 2]> {
    if job.task != "isolate-3b" {
        return Ok([&job.prompt, &job.prompt]);
    }
    let mut lines = job.prompt.lines().map(str::trim);
    match (lines.next(), lines.next(), lines.next()) {
        (Some(a), Some(b), None) if !a.is_empty() && !b.is_empty() && a != b => Ok([a, b]),
        _ => Err(reject("two distinct non-empty prompts required")),
    }
}

fn valid_ids(ids: &Value, count: u64, vocab: u64) -> bool {
    ids.as_array().is_some_and(|tokens| {
        tokens.len() as u64 == count && tokens.iter().all(|v| v.as_u64().is_some_and(|t| t < vocab))
    })
}

fn diagnostic(job: &Job, slot: usize) -> bool {
    slot == 0
        && matches!(
            job.task.as_str(),
            "diagnostic" | "diagnostic-3b" | "sample-3b"
        )
}

pub(super) fn sampling(job: &Job) -> Value {
    // Integer parameters are part of the signed placement, including the
    // counter-based RNG domain. No peer can supply an alternate policy.
    if job.task == "sample-3b" {
        json!({"method":"sha256-cdf-v1","temperature_milli":800,"top_k":40,
            "top_p_milli":900,"repetition_milli":1100,"seed":job.seed})
    } else {
        json!("greedy")
    }
}

struct Session {
    slot: usize,
    id: String,
    start: Instant,
    input: Value,
    ids: Value,
    tokens: Vec<u64>,
    items: Vec<Value>,
    offset: u64,
    wire: [u64; 2],
    report: Value,
    closed: bool,
}

struct Pipeline<'a> {
    dir: &'a Path,
    job: &'a Job,
    head: &'a mut dyn Node,
    tail: &'a mut Link,
    plan: &'a Value,
    dim: Dimensions,
    cut: u64,
    start: Instant,
    window: Window,
    binding: String,
    lengths: [u64; 2],
}
impl Pipeline<'_> {
    fn open(&mut self, slot: usize, prompt: &str) -> io::Result<Session> {
        let start = Instant::now();
        let id = digest(&json!([self.binding, slot]))?;
        let input = self.head.call(json!({"op":"encode","text":prompt}))?;
        let ids = input["ids"].clone();
        let count = ids.as_array().ok_or_else(|| reject("no tokens"))?.len() as u64;
        let capacity = if self.job.task == "isolate-3b" {
            128
        } else {
            256
        };
        ensure(
            (1..=128).contains(&count)
                && count + self.job.limit - 1 <= capacity
                && valid_ids(&ids, count, self.dim.vocab),
            "prompt or generation exceeds KV reservation",
        )?;
        Ok(Session {
            slot,
            id,
            start,
            input,
            ids,
            tokens: vec![],
            items: vec![],
            offset: 0,
            wire: [0, 0],
            report: Value::Null,
            closed: false,
        })
    }

    fn step(&mut self, s: &mut Session) -> io::Result<()> {
        let step = s.tokens.len();
        let count = s.ids.as_array().ok_or_else(|| reject("no tokens"))?.len() as u64;
        let diagnostic = diagnostic(self.job, s.slot);
        let at = Instant::now();
        let h = self
            .head
            .call(json!({"op":"decode","slot":s.slot,"cache_id":s.id,
            "offset":s.offset,"count":count,"ids":s.ids}))?;
        let front = at.elapsed().as_micros();
        let activation = decode(&h["hidden"])?;
        ensure(
            activation.len() as u64 == count * self.dim.width * 2 && h["sha"] == hash(&activation),
            "bad activation",
        )?;
        let mut request = json!({"op":"decode","slot":s.slot,"cache_id":s.id,"offset":s.offset,
            "count":count,"width":self.dim.width,"hidden":h["hidden"],"sha":h["sha"],
            "diagnostic":diagnostic,"sampling":sampling(self.job)});
        if step == 0 && self.job.task == "sample-3b" {
            request["prompt_ids"] = s.ids.clone();
        }
        self.window.check(self.job, &request)?;
        let bytes = self.tail.traffic();
        let before = Instant::now();
        let mut out = self.tail.call(request)?;
        let rear = before.elapsed().as_micros();
        let after = self.tail.traffic();
        self.window.applied("decode", &out, self.job)?;
        let next = s.offset + count;
        self.lengths[s.slot] = next;
        let resident: u64 = self.lengths.iter().sum();
        ensure(resident <= 256, "aggregate KV reservation exceeded")?;
        for (r, layers) in [(&h, self.cut), (&out, self.dim.layers - self.cut)] {
            ensure(
                r["slot"] == s.slot
                    && r["cache_id"] == s.id
                    && r["offset"] == next
                    && r["positions"] == json!([s.offset, next])
                    && r["valid_tokens"] == next
                    && r["kv_bytes"] == next * layers * self.dim.kv
                    && r["resident_kv_bytes"] == resident * layers * self.dim.kv,
                "position, mask or KV ownership mismatch",
            )?;
        }
        s.offset = next;
        let token = num(&out, "token")?;
        s.tokens.push(token);
        let answer = string(&out, "decoded")?.to_owned();
        if diagnostic {
            let logits = decode(&out["logits"])?;
            ensure(
                logits.len() as u64 == self.dim.vocab * 4
                    && logits
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|b| f32::from_le_bytes(*b).is_finite()),
                "invalid diagnostic logits",
            )?;
            std::fs::write(self.dir.join(format!("logits-{step}.bin")), &logits)?;
            out["logits_sha256"] = json!(hash(&logits));
            out.as_object_mut()
                .ok_or_else(|| reject("invalid reply"))?
                .remove("logits");
        } else {
            ensure(out.get("logits").is_none(), "unexpected diagnostic data")?;
        }
        let elapsed = s.start.elapsed().as_micros() as u64;
        let rx = after.0 - bytes.0;
        let tx = after.1 - bytes.1;
        s.wire[0] += rx;
        s.wire[1] += tx;
        s.items.push(json!({"step":step,"elapsed_us":elapsed,"prefix_us":front,"peer_us":rear,
            "prefix":h["_sample"],"prefix_kv":h["kv_bytes"],"resident_prefix_kv":h["resident_kv_bytes"],
            "activation":h["sha"],"activation_bytes":activation.len(),"tls":[rx,tx],"suffix":out}));
        let ttft = num(&s.items[0], "elapsed_us")?;
        let cold = if s.slot == 0 && step == 0 {
            json!(self.start.elapsed().as_micros())
        } else {
            s.report["cold_ttft_us"].clone()
        };
        let tps = (elapsed > ttft && step > 0).then(|| step as f64 * 1e6 / (elapsed - ttft) as f64);
        let stopping = if token == self.dim.eos {
            "eos"
        } else if s.tokens.len() as u64 == self.job.limit {
            "limit"
        } else {
            "running"
        };
        s.report = json!({"index":s.slot,"cache_id":s.id,"diagnostic":diagnostic,
            "answer":answer,"tokens":s.tokens,"stopping":stopping,
            "ttft_us":ttft,"cold_ttft_us":cold,"elapsed_us":elapsed,"decode_tps":tps,
            "tls":s.wire,"kv_bytes":[h["kv_bytes"],out["kv_bytes"]],
            "resident_kv_bytes":[h["resident_kv_bytes"],out["resident_kv_bytes"]],
            "weights":self.plan["weights"],"cut":self.cut,"layers":self.dim.layers});
        kvalah_storage::Directory::open(self.dir)
            .and_then(|d| {
                d.replace(
                    "stream.json",
                    &serde_json::to_vec(&s.report).expect("JSON value"),
                )
            })
            .map_err(io::Error::other)?;
        s.ids = json!([token]);
        if stopping != "running" {
            self.close(s)?;
        }
        Ok(())
    }

    fn close(&mut self, s: &mut Session) -> io::Result<()> {
        let req = json!({"op":"clear","slot":s.slot,"cache_id":s.id});
        self.window.check(self.job, &req)?;
        let a = self.head.call(req.clone())?;
        let b = self.tail.call(req)?;
        self.window.applied("clear", &b, self.job)?;
        self.lengths[s.slot] = 0;
        let remaining = self.lengths[1 - s.slot];
        for (r, layers) in [(&a, self.cut), (&b, self.dim.layers - self.cut)] {
            ensure(
                r["cache_id"] == s.id
                    && r["slot"] == s.slot
                    && r["offset"] == 0
                    && r["kv_bytes"] == 0
                    && r["resident_kv_bytes"] == remaining * layers * self.dim.kv,
                "KV release crossed session boundary",
            )?;
        }
        s.report["release"] = json!([a, b]);
        s.report["input"] = s.input.take();
        s.report["items"] = Value::Array(std::mem::take(&mut s.items));
        s.closed = true;
        Ok(())
    }
}

pub(super) fn generate(
    dir: &Path,
    job: &Job,
    head: &mut dyn Node,
    tail: &mut Link,
    plan: &Value,
) -> io::Result<Value> {
    let cut = num(plan, "cut")?;
    let large = job.model() == "ministral";
    let dim = dimensions(job);
    let prompts = prompts(job)?;
    let start = Instant::now();
    let (prefix, suffix) = std::thread::scope(|s| {
        let task = s.spawn(|| tail.call(json!({"op":"start","role":"suffix","cut":cut})));
        let prefix = head.call(json!({"op":"start","role":"prefix","cut":cut}))?;
        Ok::<_, io::Error>((prefix, task.join().map_err(|_| reject("worker failed"))??))
    })?;
    verify_inventory(&prefix, large, 0, cut)?;
    verify_inventory(&suffix, large, cut, dim.layers)?;
    ensure(
        prefix["pins"] == plan["pins"]
            && suffix["pins"] == plan["pins"]
            && prefix["compute_dtype"] == "float16"
            && suffix["compute_dtype"] == "float16"
            && string(&prefix, "rope_sha256")? == string(&suffix, "rope_sha256")?,
        "decoder revision or RoPE mismatch",
    )?;
    let loaded = start.elapsed().as_millis();
    save(dir, "prefix.json", &prefix)?;
    save(dir, "suffix.json", &suffix)?;
    let plan_sha = digest(plan)?;
    let binding = digest(&json!([
        plan_sha,
        string(&prefix["_sample"], "session")?,
        string(&suffix["_sample"], "session")?
    ]))?;
    let mut pipe = Pipeline {
        dir,
        job,
        head,
        tail,
        plan,
        dim,
        cut,
        start,
        window: Window::default(),
        binding,
        lengths: [0, 0],
    };
    let mut a = pipe.open(0, prompts[0])?;
    if job.task == "isolate-3b" {
        pipe.step(&mut a)?;
        ensure(!a.closed, "first session ended before interleaving")?;
    } else {
        while !a.closed {
            pipe.step(&mut a)?;
        }
        save(dir, "decoding.json", &json!([a.report]))?;
    }
    let mut b = pipe.open(1, prompts[1])?;
    while !a.closed || !b.closed {
        if !b.closed {
            pipe.step(&mut b)?;
        }
        if !a.closed {
            pipe.step(&mut a)?;
        }
    }
    pipe.head.call(json!({"op":"stop"}))?;
    pipe.tail.call(json!({"op":"stop"}))?;
    let interleaved = job.task == "isolate-3b";
    ensure(
        if interleaved {
            a.report["input"]["ids"] != b.report["input"]["ids"]
        } else {
            a.tokens == b.tokens && a.report["input"]["ids"] == b.report["input"]["ids"]
        },
        "non-distinct prompts or replay divergence",
    )?;
    let runs = json!([a.report, b.report]);
    save(dir, "decoding.json", &runs)?;
    Ok(
        json!({"load_ms":loaded,"runs":runs,"interleaved":interleaved,
        "placement_sha256":plan_sha,"sampling":sampling(job),"tls_order":["rx","tx"]}),
    )
}
