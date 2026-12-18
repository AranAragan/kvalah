//! Three fixed logical shards. Membership, roles and the numerical contract are
//! enrolled on every host before a connection is made. Workers exchange adapter updates,
//! numerical probes and receipts. The frozen base stays on each host.
use super::*;
use rounds::Journal;
pub mod audit;
mod barrier;
mod schedule;
use schedule::{Recipe, Scheduler};
const NS_DATA: &str = "07fbfc91a68f730699c8d9d07f671383679e46470d1f825280ee38d76d33e353";
const NS_IDS: &str = "c59cee0c7442c9936edd1ef85ad9977f1a69a8d2369e0dd1644b5ba2d1e77ab5";
const BLIND: &str = "0567f522dd64aa22a1c26bc12fdf4a619f45ce06574531589dd27101f0df83af";
const BLIND_IDS: &str = "06b4114738c248be73e36fb0090dbfa20f69005d43add36cbb813dce20abec89";
const BLIND_TARGETS: &str = "4f227f025f4268b85a8be59e112783b62ed8037d3c94cab8bdeb565a148786f9";
// Enroll only the screened corpus. Raw text and splits stay outside source control.
const TICKET_COUNT: usize = 99;
const TICKET_TARGETS: &str = "a4ed2ddbadeec4335ea7044fb967de825aa36e6e4df94dd9280eb09a4dd0afd7";
fn pins(job: &Job, recipe: Recipe, blind: bool) -> (&'static str, &'static str) {
    if job.ticket_data() {
        return if blind {
            (
                "e903c3e5e45c352c793c3c8302a1ccc2847671db9017917381b0f0bbbcca8750",
                "140aa571046af048c0b4327d1c9a8a2cf659cd7f51789f86d98653d7dac617f6",
            )
        } else {
            (
                "f25c90c0da9d6ec9560b855929fbf8412c9fc25c6c90f3a7eed2e1343c872d92",
                "39c7fc567c2d2ecdff6c6cdd676e0a9a72b00bb47158f112a09854b04e9e6608",
            )
        };
    }
    if blind {
        (BLIND, BLIND_IDS)
    } else if recipe.symbolic {
        (NS_DATA, NS_IDS)
    } else {
        (DATA, IDS)
    }
}

const DATA: &str = "596c3d860b02205f3d8d0ebb16b925f77304f571100619041b57793ece39efe9";
const IDS: &str = "e21f202a03a433594ce0a7d2581ad7ec5bc2de4b4d344440e4bd3ae114592571";
const A: [&str; 3] = [
    "66cd019f9ecc5b8ccbbc5f1d14a1b772351bb495dfa7275a6aa4c0af7c9f67e9",
    "a68c6d7c621d075096f93026cc1ccc3867ba167d4d056d11dc07ca2a2c3cb6ee",
    "028a998f308d3662ff41c1126db90e67c15788ba10288c9a8daa586815e0666a",
];
const SIZE: usize = 4 * 896 * 8 * 4;
fn check_start(job: &Job, r: &Value, index: usize, recipe: Recipe, blind: bool) -> io::Result<()> {
    let (data, ids) = pins(job, recipe, blind);
    let subset = super::engine01::tail::fingerprint(&job.prompt)
        .filter(|_| !blind && (recipe.hosts == 1 || recipe.mlx(index)));
    if let Some(pin) = subset {
        ensure(
            r["boundary"] == pin && r["weights"] == super::engine01::tail::FILE,
            "tail placement mismatch",
        )?;
    } else {
        ensure(r["boundary"].is_null(), "unexpected partial execution")?;
    }
    ensure(
        r["dataset"] == data
            && r["model"] == QWEN
            && r["ids"] == ids
            && r["tokenizer"] == "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539"
            && r["backend"] == if recipe.mlx(index) { "MLX" } else { "CUDA" }
            && !string(r, "device")?.is_empty(),
        "cohort model, dataset or backend",
    )
}
fn tensor(v: &Value) -> io::Result<Vec<u8>> {
    let data = decode(v)?;
    ensure(
        data.len() == SIZE
            && data
                .as_chunks::<4>()
                .0
                .iter()
                .all(|b| f32::from_le_bytes(*b).abs() < 2.0),
        "malformed adapter",
    )?;
    Ok(data)
}
fn floats(bytes: &[u8]) -> impl Iterator<Item = f64> + '_ {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f64::from(f32::from_le_bytes(*b)))
}
fn validate(r: &Value, q: &Value) -> io::Result<Vec<u8>> {
    let seed = num(q, "seed")?;
    let idx = seed
        .checked_sub(39017)
        .filter(|x| *x < 3)
        .ok_or_else(|| reject("seed"))?;
    ensure(r.get("skipped").is_none(), "unexpected abstention")?;
    let probe = q["op"] == "probe";
    let index = if probe {
        (0..8u64).map(|i| 3 * i).collect::<Vec<_>>()
    } else {
        schedule::indices(
            num(q, "k")?,
            barrier::counts(q)?,
            num(q, "shard")? as usize,
            num(q, "round")?,
        )?
    };
    let count = index.len() as u64 / 8;
    ensure(count > 0, "empty shard")?;
    if q["optimizer"] == "adam-v1" {
        let proof = r["engine"]
            .as_array()
            .ok_or_else(|| reject("missing native steps"))?;
        ensure(
            proof.len() == count as usize
                && proof.last().is_some_and(|s| s["child"] == r["child"])
                && proof.iter().enumerate().all(|(i, s)| {
                    s["step"] == i + 1
                        && s["moments"].as_array().is_some_and(|v| {
                            v.len() == 2
                                && v.iter().all(|h| {
                                    h.as_str().is_some_and(|t| {
                                        t.len() == 64 && t.bytes().all(|c| c.is_ascii_hexdigit())
                                    })
                                })
                        })
                        && s["in_bytes"].as_u64().is_some_and(|n| n >= SIZE as u64)
                        && s["out_bytes"].as_u64().is_some_and(|n| n >= SIZE as u64)
                }),
            "invalid native step proof",
        )?;
        // Probe gradients already belong to the signed result. A local
        // fit provides the remaining steps only through the private IPC pipe.
        ensure(seed == 39017, "unknown adapter")?;
        let initial = if probe {
            ensure(
                q["round"] == 0
                    && q["shard"] == 0
                    && r["parent"].is_null()
                    && q["parent"].is_null()
                    && r.get("_steps").is_none(),
                "probe lineage",
            )?;
            vec![0u8; SIZE]
        } else {
            let data = tensor(&q["delta"])?;
            ensure(
                hash(&data) == q["parent"]
                    && r["_steps"]
                        .as_array()
                        .is_some_and(|v| v.len() == proof.len()),
                "missing private step evidence",
            )?;
            data
        };
        let mut replay = audit::Chain::start(&initial, &hash(&initial))?;
        for (offset, fields) in proof.iter().enumerate() {
            let input = if probe {
                &r["grad"]
            } else {
                &r["_steps"][offset]
            };
            let data = decode(input)?;
            ensure(
                Some(STANDARD.encode(&data).as_str()) == input.as_str()
                    && ((probe && fields.get("gradient_sha256").is_none())
                        || fields["gradient_sha256"] == hash(&data)),
                "gradient representation",
            )?;
            let moments = &fields["moments"];
            let checked = replay.verify(
                (offset + 1) as u32,
                &data,
                string(fields, "child")?,
                [
                    moments[0].as_str().ok_or_else(|| reject("missing m"))?,
                    moments[1].as_str().ok_or_else(|| reject("missing v"))?,
                ],
            )?;
            if !probe || fields.get("norm").is_some() {
                for (key, norm) in [("norm", checked.before), ("clipped_norm", checked.after)] {
                    ensure(
                        fields[key]
                            .as_f64()
                            .is_some_and(|x| (x - norm).abs() <= norm * 1e-12),
                        "gradient norm",
                    )?;
                }
            }
        }
    } else {
        ensure(r.get("engine").is_none(), "unsolicited optimizer")?;
    }
    let b = tensor(&r["delta"])?;
    ensure(
        ["round", "shard", "seed", "parent"]
            .iter()
            .all(|k| r[*k] == q[*k])
            && r["indices"] == digest(&json!(index))?
            && r["frozen"] == A[idx as usize]
            && r["child"] == hash(&b)
            && r["step"] == count
            && r["tokens"] == 16 * count
            && num(r, "end_ns")? > num(r, "start_ns")?
            && r["losses"].as_array().is_some_and(|arr| {
                arr.len() == count as usize
                    && arr
                        .iter()
                        .all(|v| v.as_f64().is_some_and(|x| (0.0..100.).contains(&x)))
            }),
        "shard lineage or training",
    )?;
    Ok(b)
}
fn metric(a: impl Iterator<Item = f64>, b: impl Iterator<Item = f64>) -> io::Result<(f64, f64)> {
    let (mut xx, mut yy, mut xy, mut err) = (0., 0., 0., 0.);
    for (x, y) in a.zip(b) {
        xx += x * x;
        yy += y * y;
        xy += x * y;
        err += (x - y) * (x - y);
    }
    let cos = xy / (xx * yy).sqrt();
    let rel = (err / xx).sqrt();
    ensure(cos.is_finite() && rel.is_finite(), "non-finite parity")?;
    Ok((cos, rel))
}
fn probe_mask(job: &Job, symbolic: bool) -> &'static str {
    if job.ticket_data() {
        // SHA-256 of the eight tokenized prompt/target pairs at indices 0,3,...,21.
        "75cef3b3b664e04f1559ad6c7e8cb9abaa8822359cfc3084598a138760f5944e"
    } else if symbolic {
        "4e71025bad17490f98301f8b3622812d9ba7fea1c315df5824fe143993fc23ef"
    } else {
        "247f4b807a252a4f4f67a19d03232b7a4e2119ee34b3918ddb98d8941bba8687"
    }
}
fn parity(reference: &Value, r: &Value, q: &Value, mask: &str) -> io::Result<Value> {
    let b = validate(r, q)?;
    let first = validate(reference, q)?;
    let g = decode(&r["grad"])?;
    let base = decode(&reference["grad"])?;
    ensure(
        g.len() == SIZE && base.len() == SIZE && r["masks"] == mask,
        "gradient or mask",
    )?;
    let (cos, rel) = metric(floats(&base), floats(&g))?;
    let (step, dist) = metric(floats(&first), floats(&b))?;
    let logits = |v: &Value| -> io::Result<Vec<f64>> {
        let values: Vec<f64> = serde_json::from_value(v["sample_logits"].clone())?;
        ensure(values.len() == 64, "logit sample")?;
        Ok(values)
    };
    let (_, logit) = metric(logits(reference)?.into_iter(), logits(r)?.into_iter())?;
    let loss = |v: &Value| v["losses"][0].as_f64().ok_or_else(|| reject("loss"));
    let gap = (loss(reference)? - loss(r)?).abs();
    let accepted =
        cos >= 0.995 && rel <= 0.10 && step >= 0.95 && dist <= 0.32 && logit <= 0.02 && gap <= 0.05;
    Ok(
        json!({"accepted":accepted,"gradient_cos":cos,"gradient_rel_l2":rel,"step_cos":step,"step_rel_l2":dist,"logit_rel_l2":logit,"loss_gap":gap,"loss":loss(r)?,"gradient":hash(&g),"update":hash(&b)}),
    )
}
fn merge(parts: &[Vec<u8>]) -> io::Result<Vec<u8>> {
    ensure(
        parts.len() == 3 && parts.iter().all(|p| p.len() == SIZE),
        "missing shard",
    )?;
    let mut sum = vec![0f64; SIZE / 4];
    for p in parts {
        for (s, x) in sum.iter_mut().zip(floats(p)) {
            ensure(x.abs() < 2., "invalid value")?;
            *s += x;
        }
    }
    Ok(sum
        .into_iter()
        .flat_map(|s| ((s / 3.) as f32).to_le_bytes())
        .collect())
}
fn start() -> Value {
    json!({"op":"start","role":"train","cut":24})
}
fn probe(seed: u64) -> Value {
    json!({"op":"probe","round":0,"shard":0,"seed":seed})
}
fn fit(seed: u64, round: u64, shard: usize, parent: &str, delta: &Value) -> Value {
    json!({"op":"fit","seed":seed,"round":round,"shard":shard,"parent":parent,"delta":delta})
}
fn operation(contract: &str, seed: u64, r: u64, parent: &str) -> io::Result<String> {
    digest(&json!([contract, seed, r, parent]))
}
fn worker(
    dir: &Path,
    job: &Job,
    idx: usize,
    link: &mut Link,
    node: &mut dyn Node,
    contract: &str,
    recipe: Recipe,
) -> io::Result<Value> {
    {
        let mut expected = |req: Value| -> io::Result<Value> {
            ensure(link.receive()? == req, "unauthorized cohort operation")?;
            let result = node.call(req)?;
            link.send(result.clone())?;
            Ok(result)
        };
        check_start(job, &expected(start())?, idx, recipe, false)?;
    }
    for seed in job.seed..job.seed + job.limit {
        let mut q = probe(seed);
        if recipe.native {
            q["optimizer"] = json!("adam-v1");
        }
        ensure(link.receive()? == q, "expected probe")?;
        let res = node.call(q.clone())?;
        validate(&res, &q)?;
        link.send(res)?;
        let mut parent = hash(&vec![0; SIZE]);
        for r in 0..recipe.rounds() {
            let id = operation(contract, seed, r, &parent)?;
            let mut q = link.receive()?;
            if q["op"] == "fit" || q["op"] == "skip" {
                ensure(
                    !dir.join(format!("sealed-{id}.json")).try_exists()?,
                    "round already sealed",
                )?;
                let x = barrier::counts(&q)?;
                recipe.validate(x)?;
                ensure(
                    q == barrier::request(recipe, x, seed, r, idx, &parent, &q["delta"]),
                    "invalid parent or role",
                )?;
                publish_once(
                    dir,
                    &format!("assignment-{id}.json"),
                    &json!({"steps":x,"k":recipe.k,"parent":parent}),
                )?;
                let res = if x[idx] == 0 {
                    barrier::skipped(&q)?
                } else {
                    ensure(hash(&tensor(&q["delta"])?) == parent, "wrong parent")?;
                    let res = node.call(q.clone())?;
                    validate(&res, &q)?;
                    res
                };
                publish_once(
                    dir,
                    &format!("prepared-{id}-{}.json", string(&res, "child")?),
                    &json!({"parent":parent,"shard":idx,"submitted":res["child"]}),
                )?;
                link.send(res)?;
                q = link.receive()?;
            }
            let child = string(&q, "child")?;
            let submitted = string(&q, "submitted")?;
            ensure(
                q["op"] == "seal"
                    && q["operation"] == id
                    && [child, submitted]
                        .iter()
                        .all(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())),
                "invalid seal",
            )?;
            let receipt = kvalah_storage::Directory::open(dir)
                .and_then(|d| d.read(&format!("prepared-{id}-{submitted}.json"), 1024))
                .map_err(io::Error::other)?
                .ok_or_else(|| reject("no matching submission"))?;
            ensure(
                serde_json::from_slice::<Value>(&receipt)?
                    == json!({"parent":parent,"shard":idx,"submitted":submitted}),
                "foreign submission",
            )?;
            let ack = json!({"accepted":id,"submitted":submitted,"child":child});
            publish_once(dir, &format!("sealed-{id}.json"), &ack)?;
            link.send(ack)?;
            parent = child.to_owned();
        }
    }
    ensure(link.receive()? == json!({"op":"stop"}), "stop required")?;
    link.send(node.call(json!({"op":"stop"}))?)?;
    Ok(json!({"contract":contract,"worker":idx,"tls_bytes":link.traffic()}))
}

// Each host enforces its own duty cycle. In multi-device runs, releasing the
// next batch immediately would cause the fastest host to finish before the
// slowest host can even start. Delay release until all have rested. The local
// monitor still checks live policy, authority and revocation at dispatch.
fn release_after(replies: &[Value], count: usize) -> io::Result<Instant> {
    let delay = if count == 1 {
        0
    } else {
        let mut max = 0;
        for reply in replies {
            // dispatch authenticated the skip against the exact precommitted plan.
            if reply["skipped"] == true
                && reply["step"] == 0
                && reply["tokens"] == 0
                && reply["_sample"].is_null()
            {
                continue;
            }
            let ms = num(&reply["_sample"], "rest_ms")?;
            ensure(ms <= 110_000, "rest exceeds peer deadline")?;
            max = max.max(ms);
        }
        max
    };
    Ok(Instant::now() + std::time::Duration::from_millis(delay))
}
fn await_release(dir: &Path, at: Instant) -> io::Result<()> {
    let revoked = dir.join("revoked");
    loop {
        ensure(!revoked.try_exists()?, "cancelled before release")?;
        let remaining = at.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(100)));
    }
}

fn together(local: &mut dyn Node, links: &mut [Link], qs: &[Value]) -> io::Result<Vec<Value>> {
    std::thread::scope(|scope| {
        let threads = links
            .iter_mut()
            .zip(&qs[1..])
            .map(|(l, q)| scope.spawn(move || l.call(q.clone())))
            .collect::<Vec<_>>();
        let mut answers = vec![local.call(qs[0].clone())?];
        for thread in threads {
            answers.push(thread.join().map_err(|_| reject("worker panicked"))??);
        }
        for q in &qs[answers.len()..] {
            answers.push(local.call(q.clone())?)
        }
        Ok(answers)
    })
}
pub fn run(
    dir: &Path,
    job: &Job,
    local: &mut dyn Node,
    members: &[String],
    idx: usize,
    sockets: Vec<Pair>,
) -> io::Result<Value> {
    job.validate()?;
    let n = members.len();
    ensure(
        job.cohort_size() == Some(n)
            && idx < n
            && sockets.len() == if idx == 0 { n - 1 } else { 1 },
        "membership",
    )?;
    let recipe = Recipe::parse(job, n)?;
    // Before opening a GPU stage or publishing an assignment, refuse
    // legacy native training which cannot provide replayable steps.
    ensure(
        !recipe.native || n == 1,
        "legacy native fit lacks authorized gradient replay",
    )?;
    let (data, ids) = pins(job, recipe, false);
    let version = if job.engine01() {
        "engine01-v1"
    } else {
        "042-v2"
    };
    let plan = json!({"version":version,"job":job,"pins":members,"model":QWEN,"dataset":data,"ids":ids,"frozen":A,
 "layers":[20,21,22,23],"parameter":"self_attn.o_proj","rank":8,"alpha":16,"lr":0.004,"steps":recipe.k,"batch":8,"rounds":recipe.rounds(),"shards":3});
    let contract = digest(&plan)?;
    let mut links = sockets
        .into_iter()
        .map(|s| {
            let mut l = Link::new(s, contract.clone(), dir, QWEN, job.generation)?;
            l.bind(&plan)?;
            Ok(l)
        })
        .collect::<io::Result<Vec<_>>>()?;
    if idx != 0 {
        return worker(dir, job, idx, &mut links[0], local, &contract, recipe);
    }
    let devices = together(local, &mut links, &vec![start(); n])?;
    for (i, item) in devices.iter().enumerate() {
        check_start(job, item, i, recipe, false)?;
    }
    let rest = |items: &[Value]| release_after(items, if recipe.independent() { 1 } else { n });
    let mut next = rest(&devices)?;
    let mut db = Journal::open(&dir.join("cohort.sqlite"))?;
    let mut runs = vec![];
    for seed in job.seed..job.seed + job.limit {
        let mut q = probe(seed);
        if recipe.native {
            q["optimizer"] = json!("adam-v1");
        }
        await_release(dir, next)?;
        let refs = together(local, &mut links, &vec![q.clone(); n])?;
        next = rest(&refs)?;
        let mut scheduler = Scheduler::default();
        let checks = refs
            .iter()
            .map(|x| parity(&refs[0], x, &q, probe_mask(job, recipe.symbolic)))
            .collect::<io::Result<Vec<_>>>()?;
        save(dir, &format!("parity-{seed}.json"), &json!(checks))?;
        ensure(
            checks.iter().all(|x| x["accepted"] == true),
            "numerical compatibility rejected",
        )?;
        let mut delta = json!(STANDARD.encode(vec![0; SIZE]));
        let mut parent = hash(&vec![0; SIZE]);
        let mut rounds = vec![];
        for r in 0..recipe.rounds() {
            let now = Instant::now();
            let id = operation(&contract, seed, r, &parent)?;
            let previous = db.read(&id, &parent)?;
            let replay = previous.is_some();
            let mut receipt = if let Some(saved) = previous {
                saved
            } else {
                let (_, forecast) = scheduler.choose(recipe, Instant::now())?;
                let (x, allocation) = barrier::assignment(dir, &id, recipe, &forecast)?;
                let qs = (0..3)
                    .map(|i| barrier::request(recipe, x, seed, r, i, &parent, &delta))
                    .collect::<Vec<_>>();
                let ready = now.elapsed().as_micros();
                db.state(
                    &id,
                    "dispatch",
                    &json!({"seed":seed,"round":r,"parent":parent,"allocation":allocation}),
                )?;
                let persisted = now.elapsed().as_micros();
                await_release(dir, next)?;
                let issued = now.elapsed().as_micros();
                let (mut answers, parts) =
                    barrier::dispatch(local, &mut links, &qs, recipe.overlap(), now)?;
                let checked = now.elapsed().as_micros();
                next = rest(&answers)?;
                let combined = barrier::reduce(&parts, x)?;
                let reduced = now.elapsed().as_micros();
                for a in &mut answers {
                    a.as_object_mut()
                        .ok_or_else(|| reject("result"))?
                        .remove("_steps");
                    a.as_object_mut()
                        .ok_or_else(|| reject("result"))?
                        .remove("delta");
                }
                let saved = json!({"operation":id,"seed":seed,"round":r,"parent":parent,"delta":STANDARD.encode(&combined),"child":hash(&combined),"shards":answers,"allocation":allocation,"marks_us":[ready,persisted,issued,checked,reduced]});
                ensure(!dir.join("revoked").try_exists()?, "revoked before commit")?;
                let mut future = scheduler.clone();
                future.update(
                    saved["shards"]
                        .as_array()
                        .ok_or_else(|| reject("missing replies"))?,
                    now,
                    n,
                    0.,
                )?;
                let committing = now.elapsed().as_micros();
                db.commit(&id, &parent, &saved)?;
                let committed = now.elapsed().as_micros();
                future.charge_commit((committed - committing) as f64 / 1000.);
                scheduler = future;
                let mut complete = saved;
                complete["commit_us"] = json!([committing, committed]);
                complete
            };
            delta = receipt["delta"].take();
            parent = hash(&tensor(&delta)?);
            ensure(receipt["child"] == parent, "checkpoint child")?;
            let ack_start = now.elapsed().as_micros();
            for (i, l) in links.iter_mut().enumerate() {
                let submitted = &receipt["shards"][i + 1]["child"];
                let ack = l.call(
                    json!({"op":"seal","operation":id,"child":parent,"submitted":submitted}),
                )?;
                ensure(
                    ack == json!({"accepted":id,"submitted":submitted,"child":parent}),
                    "ack",
                )?;
                db.state(&id, "ack", &ack)?;
            }
            receipt["ack_us"] = json!([ack_start, now.elapsed().as_micros()]);
            receipt["traffic"] = json!(links.iter().map(Link::traffic).collect::<Vec<_>>());
            receipt["replay"] = json!(replay);
            receipt["wall_ms"] = json!(now.elapsed().as_millis());
            save(
                dir,
                "cohort.json",
                &json!({"seed":seed,"round":r+1,"devices":n,"child":parent,"replay":replay,"rounds":recipe.rounds(),"allocation":receipt["allocation"],"ack_us":receipt["ack_us"]}),
            )?;
            rounds.push(receipt);
        }
        runs.push(json!({"seed":seed,"parity":checks,"rounds":rounds,"child":parent}));
    }
    let stopped = together(local, &mut links, &vec![json!({"op":"stop"}); n])?;
    ensure(stopped.iter().all(|s| s["stopped"] == true), "shutdown")?;
    Ok(
        json!({"contract":contract,"devices":devices,"runs":runs,"tls_bytes":links.iter().map(Link::traffic).collect::<Vec<_>>()}),
    )
}

fn collect_answers(results: &mut [Value], reply: &Value, offset: usize) -> io::Result<()> {
    let (first, end) = match results.len() {
        864 => (1152, 2016),
        288 => (0, 288),
        TICKET_COUNT => (0, TICKET_COUNT),
        _ => return Err(reject("unsupported evaluation set")),
    };
    ensure((first..end).contains(&offset), "bad offset")?;
    let indexes = reply["indices"]
        .as_array()
        .ok_or_else(|| reject("response indices"))?;
    let batch = reply["answers"]
        .as_array()
        .ok_or_else(|| reject("generation"))?;
    ensure(
        reply["offset"] == offset
            && reply["finite"] == true
            && indexes.len() == batch.len()
            && batch.len() == 64.min(end - offset),
        "incomplete or non-finite generation",
    )?;
    for (row, index) in batch.iter().zip(indexes) {
        let pos = index
            .as_u64()
            .and_then(|x| x.checked_sub(first as u64))
            .and_then(|i| usize::try_from(i).ok())
            .ok_or_else(|| reject("invalid row"))?;
        let dest = results
            .get_mut(pos)
            .ok_or_else(|| reject("row outside evaluation"))?;
        ensure(
            dest.is_null()
                && row.as_array().is_some_and(|tokens| {
                    (1..=4).contains(&tokens.len())
                        && tokens.iter().enumerate().all(|(i, v)| {
                            v.as_u64().is_some_and(|a| {
                                a < 151936 && (a != 151645 || i + 1 == tokens.len())
                            })
                        })
                }),
            "duplicate or invalid answer",
        )?;
        *dest = row.clone();
    }
    Ok(())
}
fn grade(local: &mut dyn Node, blind: bool, tickets: bool) -> io::Result<Vec<Value>> {
    let (first, end) = if tickets {
        (0, TICKET_COUNT)
    } else if blind {
        (0, 288)
    } else {
        (1152, 2016)
    };
    let mut results = vec![Value::Null; end - first];
    for i in (first..end).step_by(64) {
        let reply = local.call(json!({"op":"score","offset":i}))?;
        collect_answers(&mut results, &reply, i)?;
    }
    ensure(results.iter().all(Value::is_array), "missing answer")?;
    Ok(results)
}
pub fn evaluate(
    dir: &Path,
    job: &Job,
    local: &mut dyn Node,
    report: &Value,
    blind: bool,
) -> io::Result<Value> {
    ensure(
        report["state"] == "completed"
            && report["job"] == serde_json::to_value(job)?
            && job.model() == "cohort",
        "no completed run",
    )?;
    job.validate()?;
    let tickets = job.ticket_data();
    ensure(!tickets || blind, "ticket evaluation must be held out")?;
    let run = &report["result"];
    let n = job
        .cohort_size()
        .ok_or_else(|| reject("invalid cohort size"))?;
    let recipe = Recipe::parse(job, n)?;
    let (dataset, _) = pins(job, recipe, blind);
    ensure(!blind || !recipe.symbolic, "holdout not for NS")?;
    let db = Journal::open(&dir.join("cohort.sqlite"))?;
    let start = local.call(json!({"op":"start","role":"evaluate","cut":24}))?;
    check_start(job, &start, 0, recipe, blind)?;
    ensure(
        digest(&start["targets"])?
            == if tickets {
                TICKET_TARGETS
            } else if blind {
                BLIND_TARGETS
            } else {
                "22c80a52acc0fab680cd48e97ef948c2a0ef24eb2eff043e63cd231d3ccfe2a2"
            },
        "evaluation labels",
    )?;
    let base = grade(local, blind, tickets)?;
    let mut results = vec![];
    for (i, seed) in (job.seed..job.seed + job.limit).enumerate() {
        let mut parent = hash(&vec![0; SIZE]);
        let mut delta = Value::Null;
        for r in 0..recipe.rounds() {
            let id = operation(string(run, "contract")?, seed, r, &parent)?;
            let mut v = db
                .read(&id, &parent)?
                .ok_or_else(|| reject("missing committed round"))?;
            delta = v["delta"].take();
            parent = hash(&tensor(&delta)?);
            ensure(
                v["child"] == parent && v["seed"] == seed && v["round"] == r,
                "checkpoint",
            )?;
        }
        ensure(run["runs"][i]["child"] == parent, "final adapter")?;
        let mut outputs = vec![];
        let mut file = Value::Null;
        for op in ["attach", "reload"] {
            let reply = local.call(json!({"op":op,"seed":seed,"parent":parent,"delta":delta}))?;
            ensure(
                reply["loaded"] == parent
                    && reply["frozen"] == A[(seed - 39017) as usize]
                    && reply["reload"] == (op == "reload")
                    && (op == "attach" || reply["file"] == file),
                "export identity",
            )?;
            file = reply["file"].clone();
            outputs.push(grade(local, blind, tickets)?);
        }
        results.push(json!({"seed":seed,"child":parent,"file":file,"exact_reload":outputs[0]==outputs[1],"generated":outputs[0],"reloaded":outputs[1]}));
    }
    ensure(
        local.call(json!({"op":"stop"}))?["stopped"] == true,
        "evaluation exit",
    )?;
    Ok(
        json!({"dataset":dataset,"padding_diagnostic":start["padding"],"evaluator":if tickets{"equal-length-fp16-043-v1"}else if blind{"equal-length-fp16-042-v1"}else{"equal-length-fp16-v1"},"targets":start["targets"],"base":base,"runs":results,"contract":run["contract"]}),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ticket_trial_rejects_changed_arms_and_unpinned_data() {
        let mut job = Job {
            experiment: "route-043-unit".into(),
            task: "cohort-3".into(),
            seed: 39017,
            limit: 1,
            generation: 1,
            prompt: "perf-B-4".into(),
        };
        job.validate().unwrap();
        let recipe = Recipe::parse(&job, 3).unwrap();
        let (data, ids) = pins(&job, recipe, false);
        assert_ne!(data, DATA);
        assert_ne!(ids, IDS);
        let mut other: Job = serde_json::from_value(serde_json::to_value(&job).unwrap()).unwrap();
        other.experiment = "control".into();
        assert_ne!(probe_mask(&job, false), probe_mask(&other, false));
        assert_ne!(probe_mask(&job, false), probe_mask(&other, true));
        let mut start = json!({"model":QWEN,"dataset":data,"ids":ids,"tokenizer":"c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539","backend":"CUDA","device":"test"});
        check_start(&job, &start, 1, recipe, false).unwrap();
        assert!(check_start(&job, &start, 1, recipe, true).is_err());
        assert!(check_start(&job, &start, 2, recipe, false).is_err());
        start["ids"] = json!(IDS);
        assert!(check_start(&job, &start, 1, recipe, false).is_err());
        job.seed += 1;
        assert!(job.validate().is_err());
        job.seed -= 1;
        job.task = "cohort-2".into();
        assert!(job.validate().is_err());
        job.task = "cohort-1".into();
        assert!(job.validate().is_err());
        job.prompt = "perf-A-4".into();
        assert!(job.validate().is_ok());
        job.limit = 2;
        assert!(job.validate().is_err());
    }
    #[test]
    fn ticket_final_batch_has_no_duplicates_or_missing_rows() {
        let mut result = vec![Value::Null; TICKET_COUNT];
        let mut batch = json!({"offset":64,"indices":(64..TICKET_COUNT).collect::<Vec<_>>(),
        "answers":vec![vec![32,151645];TICKET_COUNT-64],"finite":true});
        collect_answers(&mut result, &batch, 64).unwrap();
        assert!(collect_answers(&mut result, &batch, 64).is_err());
        batch["indices"][0] = json!(TICKET_COUNT);
        assert!(collect_answers(&mut vec![Value::Null; TICKET_COUNT], &batch, 64).is_err());
    }
    #[test]
    fn release_waits_for_the_longest_rest_and_rejects_unbounded_delays() {
        let sample = |ms| json!({"_sample":{"rest_ms":ms}});
        let start = Instant::now();
        let next = release_after(&[sample(5), sample(20), sample(8)], 3).unwrap();
        assert!(next.duration_since(start) >= std::time::Duration::from_millis(20));
        assert!(release_after(&[sample(110001)], 3).is_err());
        assert!(release_after(&[Value::Null], 3).is_err());
        let skip = json!({"skipped":true,"step":0,"tokens":0});
        assert!(release_after(&[sample(10), sample(10), skip], 2).is_ok());
        assert!(
            release_after(
                &[sample(5), json!({"skipped":true,"step":1,"tokens":16})],
                2
            )
            .is_err()
        );
    }
    #[test]
    fn scoring_restores_prompt_order_and_fails_on_missing_or_non_finite_rows() {
        let i = (1984..2016).rev().collect::<Vec<_>>();
        let answers = i.iter().map(|v| vec![*v, 151645]).collect::<Vec<_>>();
        let good = json!({"offset":1984,"indices":i,"answers":answers,"finite":true});
        let mut result = vec![Value::Null; 864];
        collect_answers(&mut result, &good, 1984).unwrap();
        assert_eq!(result[863], json!([2015, 151645]));
        assert!(collect_answers(&mut result, &good, 1984).is_err());
        for bad in [json!(1984), json!(2016), json!(1151)] {
            let mut r = good.clone();
            r["indices"][0] = bad;
            assert!(collect_answers(&mut vec![Value::Null; 864], &r, 1984).is_err());
        }
        let mut bad = good;
        bad["finite"] = json!(false);
        assert!(collect_answers(&mut vec![Value::Null; 864], &bad, 1984).is_err());
    }
    #[test]
    fn quorum_requires_three_bounded_tensors() {
        let a = vec![0; SIZE];
        let b = 1f32.to_le_bytes().repeat(SIZE / 4);
        let c = (-1f32).to_le_bytes().repeat(SIZE / 4);
        assert_eq!(merge(&[a.clone(), b.clone(), c.clone()]).unwrap(), a);
        assert!(merge(&[b.clone(), c.clone()]).is_err());
        assert!(merge(&[b, c, f32::NAN.to_le_bytes().repeat(SIZE / 4)]).is_err());
    }
    #[test]
    fn parity_rejects_zero_and_tracks_direction() {
        assert!(metric([0.].into_iter(), [1.].into_iter()).is_err());
        assert_eq!(
            metric([1.].into_iter(), [-1.].into_iter()).unwrap(),
            (-1., 2.)
        );
    }
    #[test]
    fn contract_fences_each_round_and_seed() {
        let a = operation("a", 39017, 0, "p").unwrap();
        for (c, s, r, p) in [
            ("b", 39017, 0, "p"),
            ("a", 39018, 0, "p"),
            ("a", 39017, 1, "p"),
            ("a", 39017, 0, "x"),
        ] {
            assert_ne!(a, operation(c, s, r, p).unwrap());
        }
    }
}

// The original probes are signed and private. Unit tests in hosted builds
// cover denial only. Run replay locally with the approved evidence directory.
#[cfg(test)]
mod checked_steps {
    use super::*;
    #[test]
    fn a_missing_native_witness_cannot_pass() {
        let q = json!({"optimizer":"adam-v1","op":"probe","seed":39017,"round":0,"shard":0});
        assert!(validate(&json!({}), &q).is_err());
    }
    #[test]
    fn replay_operator_probes_or_reject_missing_bytes() {
        let mut q = probe(39017);
        q["optimizer"] = json!("adam-v1");
        let Some(root) = std::env::var_os("KVALAH_ADAM_REPLAY") else {
            assert!(audit::Chain::start(&[], "").is_err());
            return;
        };
        let mut n = 0;
        for f in std::fs::read_dir(root).unwrap() {
            let f = f.unwrap();
            if !f.file_name().to_string_lossy().starts_with("aud-") {
                continue;
            }
            let r: Value = serde_json::from_slice(&std::fs::read(f.path()).unwrap()).unwrap();
            let first = validate(&r, &q).unwrap();
            for variant in 0..10 {
                let mut x = r.clone();
                match variant {
                    0 => x["engine"][0]["moments"].as_array_mut().unwrap().reverse(),
                    1 => x["engine"][0]["step"] = json!(2),
                    2 => x["engine"] = json!([]),
                    3 => x["engine"]
                        .as_array_mut()
                        .unwrap()
                        .push(r["engine"][0].clone()),
                    4 => x["grad"] = r["delta"].clone(),
                    5 => x["parent"] = r["child"].clone(),
                    6 => x["shard"] = json!(1),
                    7 => x["grad"] = Value::Null,
                    8 => {
                        let mut b = decode(&r["grad"]).unwrap();
                        b[..4].copy_from_slice(&f32::NAN.to_le_bytes());
                        x["grad"] = json!(STANDARD.encode(b));
                    }
                    _ => {
                        let mut b = first.clone();
                        b[0] ^= 1;
                        let pin = hash(&b);
                        x["child"] = json!(pin);
                        x["engine"][0]["child"] = json!(pin);
                        x["delta"] = json!(STANDARD.encode(b));
                    }
                }
                assert!(validate(&x, &q).is_err(), "accepted mutation {variant}");
            }
            assert_eq!(first, validate(&r, &q).unwrap());
            n += 1;
        }
        assert_eq!(n, 6);
        println!("signed source replays={n}, rejected mutations={}", n * 10);
    }
}
