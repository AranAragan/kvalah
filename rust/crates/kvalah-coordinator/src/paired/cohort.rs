//! Three fixed logical shards. Membership, roles and the numerical contract are
//! enrolled on every host before a connection is made. Workers exchange adapter updates,
//! numerical probes and receipts. The frozen base stays on each host.
use super::*;
use rounds::Journal;

const DATA: &str = "596c3d860b02205f3d8d0ebb16b925f77304f571100619041b57793ece39efe9";
const IDS: &str = "e21f202a03a433594ce0a7d2581ad7ec5bc2de4b4d344440e4bd3ae114592571";
const A: [&str; 3] = [
    "66cd019f9ecc5b8ccbbc5f1d14a1b772351bb495dfa7275a6aa4c0af7c9f67e9",
    "a68c6d7c621d075096f93026cc1ccc3867ba167d4d056d11dc07ca2a2c3cb6ee",
    "028a998f308d3662ff41c1126db90e67c15788ba10288c9a8daa586815e0666a",
];
const SIZE: usize = 4 * 896 * 8 * 4;
const ROUNDS: u64 = 12;
fn check_start(r: &Value, index: usize) -> io::Result<()> {
    ensure(
        r["dataset"] == DATA
            && r["model"] == QWEN
            && r["ids"] == IDS
            && r["tokenizer"] == "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539"
            && r["backend"] == if index == 2 { "MLX" } else { "CUDA" }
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
    let probe = q["op"] == "probe";
    let count = if probe { 1 } else { 4 };
    let first = num(q, "round")? * 96 + num(q, "shard")?;
    let index = (0..count * 8).map(|i| first + 3 * i).collect::<Vec<_>>();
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
fn parity(reference: &Value, r: &Value, q: &Value) -> io::Result<Value> {
    let b = validate(r, q)?;
    let first = validate(reference, q)?;
    let g = decode(&r["grad"])?;
    let base = decode(&reference["grad"])?;
    ensure(
        g.len() == SIZE
            && base.len() == SIZE
            && r["masks"] == "247f4b807a252a4f4f67a19d03232b7a4e2119ee34b3918ddb98d8941bba8687",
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
) -> io::Result<Value> {
    {
        let mut expected = |req: Value| -> io::Result<Value> {
            ensure(link.receive()? == req, "unauthorized cohort operation")?;
            let result = node.call(req)?;
            link.send(result.clone())?;
            Ok(result)
        };
        check_start(&expected(start())?, idx)?;
    }
    for seed in job.seed..job.seed + job.limit {
        let q = probe(seed);
        ensure(link.receive()? == q, "expected probe")?;
        let res = node.call(q.clone())?;
        validate(&res, &q)?;
        link.send(res)?;
        let mut parent = hash(&vec![0; SIZE]);
        for r in 0..ROUNDS {
            let id = operation(contract, seed, r, &parent)?;
            let mut q = link.receive()?;
            if q["op"] == "fit" {
                ensure(
                    q == fit(seed, r, idx, &parent, &q["delta"])
                        && hash(&tensor(&q["delta"])?) == parent,
                    "invalid parent or role",
                )?;
                let res = node.call(q.clone())?;
                validate(&res, &q)?;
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
        job.task == format!("cohort-{n}")
            && idx < n
            && sockets.len() == if idx == 0 { n - 1 } else { 1 },
        "membership",
    )?;
    let plan = json!({"version":"041-v1","job":job,"pins":members,"model":QWEN,"dataset":DATA,"ids":IDS,"frozen":A,
 "layers":[20,21,22,23],"parameter":"self_attn.o_proj","rank":8,"alpha":16,"lr":0.004,"steps":4,"batch":8,"rounds":ROUNDS,"shards":3});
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
        return worker(dir, job, idx, &mut links[0], local, &contract);
    }
    let devices = together(local, &mut links, &vec![start(); n])?;
    for (i, item) in devices.iter().enumerate() {
        check_start(item, i)?;
    }
    let mut next = release_after(&devices, n)?;
    let mut db = Journal::open(&dir.join("cohort.sqlite"))?;
    let mut runs = vec![];
    for seed in job.seed..job.seed + job.limit {
        let q = probe(seed);
        await_release(dir, next)?;
        let refs = together(local, &mut links, &vec![q.clone(); n])?;
        next = release_after(&refs, n)?;
        let checks = refs
            .iter()
            .map(|x| parity(&refs[0], x, &q))
            .collect::<io::Result<Vec<_>>>()?;
        save(dir, &format!("parity-{seed}.json"), &json!(checks))?;
        ensure(
            checks.iter().all(|x| x["accepted"] == true),
            "numerical compatibility rejected",
        )?;
        let mut delta = json!(STANDARD.encode(vec![0; SIZE]));
        let mut parent = hash(&vec![0; SIZE]);
        let mut rounds = vec![];
        for r in 0..ROUNDS {
            let now = Instant::now();
            let id = operation(&contract, seed, r, &parent)?;
            let previous = db.read(&id, &parent)?;
            let replay = previous.is_some();
            let mut receipt = if let Some(saved) = previous {
                saved
            } else {
                let qs = (0..3)
                    .map(|i| fit(seed, r, i, &parent, &delta))
                    .collect::<Vec<_>>();
                db.state(
                    &id,
                    "dispatch",
                    &json!({"seed":seed,"round":r,"parent":parent}),
                )?;
                await_release(dir, next)?;
                let mut answers = together(local, &mut links, &qs)?;
                next = release_after(&answers, n)?;
                let parts = answers
                    .iter()
                    .zip(&qs)
                    .map(|(v, q)| validate(v, q))
                    .collect::<io::Result<Vec<_>>>()?;
                let combined = merge(&parts)?;
                for a in &mut answers {
                    a.as_object_mut()
                        .ok_or_else(|| reject("result"))?
                        .remove("delta");
                }
                let saved = json!({"operation":id,"seed":seed,"round":r,"parent":parent,"delta":STANDARD.encode(&combined),"child":hash(&combined),"shards":answers});
                ensure(!dir.join("revoked").try_exists()?, "revoked before commit")?;
                db.commit(&id, &parent, &saved)?;
                saved
            };
            delta = receipt["delta"].take();
            parent = hash(&tensor(&delta)?);
            ensure(receipt["child"] == parent, "checkpoint child")?;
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
            receipt["replay"] = json!(replay);
            receipt["wall_ms"] = json!(now.elapsed().as_millis());
            save(
                dir,
                "cohort.json",
                &json!({"seed":seed,"round":r+1,"devices":n,"child":parent,"replay":replay}),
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
            && batch.len() == 64.min(2016 - offset),
        "incomplete or non-finite generation",
    )?;
    for (row, index) in batch.iter().zip(indexes) {
        let pos = index
            .as_u64()
            .and_then(|x| x.checked_sub(1152))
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
fn grade(local: &mut dyn Node) -> io::Result<Vec<Value>> {
    let mut results = vec![Value::Null; 864];
    for i in (1152..2016usize).step_by(64) {
        let reply = local.call(json!({"op":"score","offset":i}))?;
        collect_answers(&mut results, &reply, i)?;
    }
    ensure(results.iter().all(Value::is_array), "missing answer")?;
    Ok(results)
}
pub fn evaluate(dir: &Path, job: &Job, local: &mut dyn Node, report: &Value) -> io::Result<Value> {
    ensure(
        report["state"] == "completed"
            && report["job"] == serde_json::to_value(job)?
            && job.model() == "cohort",
        "no completed run",
    )?;
    let run = &report["result"];
    let db = Journal::open(&dir.join("cohort.sqlite"))?;
    let start = local.call(json!({"op":"start","role":"evaluate","cut":24}))?;
    check_start(&start, 0)?;
    ensure(
        digest(&start["targets"])?
            == "22c80a52acc0fab680cd48e97ef948c2a0ef24eb2eff043e63cd231d3ccfe2a2",
        "evaluation labels",
    )?;
    let base = grade(local)?;
    let mut results = vec![];
    for (i, seed) in (job.seed..job.seed + job.limit).enumerate() {
        let mut parent = hash(&vec![0; SIZE]);
        let mut delta = Value::Null;
        for r in 0..ROUNDS {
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
            outputs.push(grade(local)?);
        }
        results.push(json!({"seed":seed,"child":parent,"file":file,"exact_reload":outputs[0]==outputs[1],"generated":outputs[0],"reloaded":outputs[1]}));
    }
    ensure(
        local.call(json!({"op":"stop"}))?["stopped"] == true,
        "evaluation exit",
    )?;
    Ok(
        json!({"dataset":DATA,"padding_diagnostic":start["padding"],"evaluator":"equal-length-fp16-v1","targets":start["targets"],"base":base,"runs":results,"contract":run["contract"]}),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_waits_for_the_longest_rest_and_rejects_unbounded_delays() {
        let sample = |ms| json!({"_sample":{"rest_ms":ms}});
        let start = Instant::now();
        let next = release_after(&[sample(5), sample(20), sample(8)], 3).unwrap();
        assert!(next.duration_since(start) >= std::time::Duration::from_millis(20));
        assert!(release_after(&[sample(110001)], 3).is_err());
        assert!(release_after(&[Value::Null], 3).is_err());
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
