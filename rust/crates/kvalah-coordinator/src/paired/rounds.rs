//! A single profile writer with a durable, two-of-two FFA-LoRA round journal.
//! GPU work and signature/weight verification never occupy a SQLite transaction.
use super::*;
use rusqlite::{Connection, OptionalExtension, params};
const N: usize = 896 * 4;
fn sql(e: rusqlite::Error) -> io::Error {
    io::Error::other(e)
}
pub(super) struct Journal {
    db: Connection,
}
impl Journal {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let db = Connection::open(path).map_err(sql)?;
        db.execute_batch("PRAGMA synchronous=FULL;
   CREATE TABLE IF NOT EXISTS events (seq INTEGER PRIMARY KEY, operation TEXT NOT NULL, phase TEXT NOT NULL, details BLOB NOT NULL);
   CREATE TABLE IF NOT EXISTS committed (operation TEXT PRIMARY KEY, parent TEXT NOT NULL, digest TEXT NOT NULL, body BLOB NOT NULL);").map_err(sql)?;
        Ok(Self { db })
    }
    pub(super) fn state(&self, id: &str, phase: &str, details: &Value) -> io::Result<()> {
        self.db
            .execute(
                "INSERT INTO events(operation,phase,details) VALUES(?,?,?)",
                params![id, phase, serde_json::to_vec(details)?],
            )
            .map_err(sql)?;
        Ok(())
    }
    pub(super) fn read(&self, id: &str, parent: &str) -> io::Result<Option<Value>> {
        let row = self
            .db
            .query_row(
                "SELECT parent,digest,body FROM committed WHERE operation=?",
                [id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(sql)?;
        if let Some((p, h, b)) = row {
            ensure(p == parent && h == hash(&b), "corrupt checkpoint")?;
            let value: Value = serde_json::from_slice(&b)?;
            ensure(
                value["parent"] == parent && value["operation"] == id,
                "wrong checkpoint lineage",
            )?;
            Ok(Some(value))
        } else {
            Ok(None)
        }
    }
    pub(super) fn commit(&mut self, id: &str, parent: &str, v: &Value) -> io::Result<()> {
        ensure(
            v["operation"] == id && v["parent"] == parent,
            "foreign commit",
        )?;
        let bytes = serde_json::to_vec(v)?;
        let proof = hash(&bytes);
        let tx = self.db.transaction().map_err(sql)?;
        tx.execute(
            "INSERT INTO committed VALUES(?,?,?,?)",
            params![id, parent, proof, bytes],
        )
        .map_err(sql)?;
        tx.execute(
            "INSERT INTO events(operation,phase,details) VALUES(?,'committed',?)",
            params![id, proof.as_bytes()],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    }
}
fn tensor(b: &[u8]) -> io::Result<Vec<f64>> {
    ensure(b.len() == N * 4, "tensor dimensions")?;
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|item| {
            let x = f32::from_le_bytes(*item);
            ensure(x.is_finite() && x.abs() < 2.0, "unbounded adapter")?;
            Ok(f64::from(x))
        })
        .collect()
}
fn combine(a: &[u8], b: &[u8]) -> String {
    hash(&[a, b].concat())
}
fn merge(left: &[u8], right: &[u8], m: u64, n: u64) -> io::Result<Vec<u8>> {
    ensure(
        (1..=4096).contains(&m) && (1..=4096).contains(&n),
        "wrong weight",
    )?;
    let left = tensor(left)?;
    let right = tensor(right)?;
    Ok(left
        .into_iter()
        .zip(right)
        .flat_map(|(x, y)| (((x * m as f64 + y * n as f64) / (m + n) as f64) as f32).to_le_bytes())
        .collect())
}
fn canonical(mut v: Value) -> io::Result<String> {
    v.sort_all_objects();
    digest(&v)
}
fn qualify(v: &Value, job: &Job) -> io::Result<Vec<u8>> {
    verify_inventory(v, false, 0, 24)?;
    let a = decode(&v["a"])?;
    tensor(&a)?;
    ensure(
        v["frozen"] == hash(&a)
            && v["parent"] == combine(&a, &vec![0; N * 4])
            && v["dataset"] == canonical(v["rows"].clone())?
            && v["recipe"]
                == json!({"alpha":8,"clip":1,"dtype":"float32","grad_accum":2,"lr":0.003,
 "optimizer":"AdamW","parameter":"layers.23.self_attn.q_proj","rank":4,"seed":job.seed}),
        "FFA contract",
    )?;
    if job.model() == "qwen" {
        ensure(
            v["dataset"] == "19b56080863a24f48c720eaff4bb4154fd2b21f8c0e2a7522154872fdb93be82"
                && v["frozen"]
                    == "058a812cfa1ebc89550f87bd8527508ac6733f5ce0181ee6b12c96d3c42f68c7",
            "historical pin",
        )?;
    }
    Ok(a)
}
fn load(node: &mut dyn Node, init: &Value) -> io::Result<Value> {
    node.call(json!({"op":"reset_round"}))?;
    let r = node.call(init.clone())?;
    ensure(
        r["loaded"] == init["parent"] && r["round"] == init["round"] && r["shard"] == init["shard"],
        "parent not loaded",
    )?;
    Ok(r)
}
fn contribute(node: &mut dyn Node, init: &Value) -> io::Result<Value> {
    let begin = load(node, init)?;
    steps_after_admission(node, init, begin)
}
fn steps_after_admission(node: &mut dyn Node, init: &Value, begin: Value) -> io::Result<Value> {
    let mut steps = vec![];
    for i in 0..12 {
        let r = node.call(json!({"op":"step","step":i}))?;
        ensure(
            r["step"] == i + 1
                && r["round_id"] == init["round_id"]
                && r["clipped"]
                    .as_f64()
                    .is_some_and(|x| (0.0..=1.0001).contains(&x))
                && r["loss"].as_f64().is_some_and(f64::is_finite),
            "incomplete training",
        )?;
        steps.push(r);
    }
    let update = node.call(json!({"op":"update"}))?;
    ensure(
        steps[11]["digest"] == update["digest"],
        "terminal tensor differs",
    )?;
    Ok(json!({"loaded":begin,"steps":steps,"update":update}))
}
fn verify_update(v: &Value, init: &Value, hello: &Value, a: &[u8]) -> io::Result<(Vec<u8>, u64)> {
    let u = &v["update"];
    for k in ["dataset", "model", "recipe", "frozen"] {
        ensure(u[k] == hello[k], "incompatible contribution")?;
    }
    for k in ["round", "round_id", "shard", "parent"] {
        ensure(u[k] == init[k], "duplicate shard or stale update")?;
    }
    let shard = num(u, "shard")? as usize;
    ensure(
        shard < 2
            && v["loaded"]["loaded"] == u["parent"]
            && v["loaded"]["round_id"] == u["round_id"],
        "wrong loaded checkpoint",
    )?;
    let mut tokens = 0;
    for i in (shard..48).step_by(2) {
        tokens += hello["rows"][i][1]
            .as_array()
            .ok_or_else(|| reject("missing target"))?
            .len() as u64;
    }
    let raw = decode(&u["b"])?;
    tensor(&raw)?;
    ensure(
        u["step"] == 12 && u["tokens"] == tokens && u["digest"] == combine(a, &raw),
        "invalid terminal update",
    )?;
    Ok((raw, tokens))
}
fn grade(local: &mut dyn Node, quality: bool) -> io::Result<Value> {
    if !quality {
        return local.call(json!({"op":"measure"}));
    }
    let mut grades = vec![];
    for i in (48..160).step_by(8) {
        grades.push(local.call(json!({"op":"grade","start":i}))?);
    }
    Ok(json!(grades))
}
fn calibrate(peer: &mut Link) -> io::Result<Vec<[u64; 3]>> {
    let mut samples = Vec::new();
    for _ in 0..8 {
        let a = link::clock_ns()?;
        let b = num(&peer.call(json!({"op":"clock"}))?, "time_ns")?;
        samples.push([a, b, link::clock_ns()?]);
    }
    Ok(samples)
}
pub(super) fn train(
    dir: &Path,
    job: &Job,
    local: &mut dyn Node,
    mut remote: Option<&mut Link>,
    caps: &Value,
) -> io::Result<Value> {
    let quality = job.model() == "routing";
    let parallel = matches!(job.task.as_str(), "parallel" | "quality");
    let mut journal = Journal::open(&dir.join("rounds.sqlite"))?;
    let start = Instant::now();
    let launch = json!({"op":"start","role":"train","cut":24});
    let hello = local.call(launch.clone())?;
    let a = qualify(&hello, job)?;
    save(dir, "train-local.json", &hello)?;
    let identities = if let Some(link) = remote.as_deref_mut() {
        let peer = link.call(launch)?;
        let other = qualify(&peer, job)?;
        ensure(
            a == other && hello["dataset"] == peer["dataset"] && hello["recipe"] == peer["recipe"],
            "worker contract divergence",
        )?;
        save(dir, "train-peer.json", &peer)?;
        json!([caps[0]["identity"], caps[1]["identity"]])
    } else {
        json!([caps["identity"], caps["identity"]])
    };
    let loaded = start.elapsed().as_millis();
    let mut parent = hello["parent"].clone();
    let mut b = Value::Null;
    let mut rounds = vec![];
    let mut base_grade = Value::Null;
    let mut replayed = 0;
    for epoch in 0..2 {
        let plan = json!({"epoch":epoch,"model":QWEN,"dataset":hello["dataset"],"recipe":hello["recipe"],"parent":parent,
   "frozen":hello["frozen"],"shards":[(0..48).step_by(2).collect::<Vec<_>>(),(1..48).step_by(2).collect::<Vec<_>>()],"steps":12});
        let round = canonical(plan.clone())?;
        let id = canonical(json!({"round":round,"job":job,"participants":identities}))?;
        let meta = json!({"operation":id,"generation":job.generation,"round_id":round,"parent":parent,"participants":identities,
   "expected_shards":[0,1],"policy":"both or abort","plan":plan});
        let p = parent.as_str().ok_or_else(|| reject("invalid parent"))?;
        let init = |shard: u64| json!({"op":"init","operation":id,"round":epoch,"round_id":round,"dataset":hello["dataset"],"shard":shard,"parent":parent,"b":b});
        let left = init(0);
        let right = init(1);
        let committed = if let Some(v) = journal.read(&id, p)? {
            ensure(
                v["meta"] == meta && v["child"] == combine(&a, &decode(&v["b"])?),
                "invalid replay",
            )?;
            replayed += 1;
            v
        } else {
            journal.state(&id, "ready", &meta)?;
            if epoch == 0 {
                let loaded = load(local, &left)?;
                ensure(loaded["round_id"] == round, "plan changed")?;
                base_grade = grade(local, quality)?;
                save(dir, "base-grade.json", &base_grade)?;
            }
            let before = remote.as_deref_mut().map(calibrate).transpose()?;
            let t = Instant::now();
            journal.state(&id, "training", &meta)?;
            let training = if let Some(link) = remote.as_deref_mut() {
                if parallel {
                    // Rendezvous only once, after both parents have loaded. Respect the
                    // longer admission delay; every step still rechecks its own governor.
                    let (a_loaded, b_loaded) = std::thread::scope(|s| {
                        let remote = s.spawn(|| load(link, &right));
                        let here = load(local, &left)?;
                        Ok::<_, io::Error>((
                            here,
                            remote.join().map_err(|_| reject("participant absent"))??,
                        ))
                    })?;
                    let rest = num(&a_loaded["_sample"], "rest_ms")?
                        .max(num(&b_loaded["_sample"], "rest_ms")?);
                    ensure(rest < 60_000, "admission delay outside session")?;
                    std::thread::sleep(std::time::Duration::from_millis(rest));
                    std::thread::scope(|s| {
                        let second = s.spawn(|| steps_after_admission(link, &right, b_loaded));
                        let first = steps_after_admission(local, &left, a_loaded)?;
                        Ok::<_, io::Error>((
                            first,
                            second
                                .join()
                                .map_err(|_| reject("training interrupted"))??,
                        ))
                    })
                } else {
                    contribute(local, &left)
                        .and_then(|first| Ok((first, contribute(link, &right)?)))
                }
            } else {
                contribute(local, &left).and_then(|first| Ok((first, contribute(local, &right)?)))
            };
            let (first, second) = training.inspect_err(|_| {
                let _ = journal.state(&id, "interrupted", &meta);
            })?;
            let compute = t.elapsed().as_millis();
            let after = remote.as_deref_mut().map(calibrate).transpose()?;
            journal.state(&id, "verifying", &meta)?;
            let (x, m) = verify_update(&first, &left, &hello, &a)?;
            let (y, n) = verify_update(&second, &right, &hello, &a)?;
            journal.state(&id, "aggregating", &meta)?;
            let aggregate = merge(&x, &y, m, n)?;
            let child = combine(&a, &aggregate);
            let data = STANDARD.encode(aggregate);
            journal.state(&id, "evaluating", &meta)?;
            let evaluation = load(
                local,
                &json!({"op":"init","round":epoch+1,"dataset":hello["dataset"],"shard":0,"parent":child,"b":data}),
            )?;
            let grades = grade(local, quality)?;
            let v = json!({"operation":id,"meta":meta,"parent":parent,"child":child,"b":data,"tokens":m+n,"clock_before":before,"clock_after":after,
    "updates":[first,second],"evaluation":evaluation,"grades":grades,"training_ms":compute,"round_ms":t.elapsed().as_millis()});
            journal.commit(&id, p, &v)?;
            v
        };
        save(dir, &format!("round-{epoch}.json"), &committed)?;
        if let Some(link) = remote.as_deref_mut() {
            let ack = link.call(
                json!({"op":"ack","submission":committed["updates"][1]["update"]["digest"],"operation":id,"child":committed["child"],"round":epoch}),
            )?;
            ensure(
                ack["child"] == committed["child"] && ack["operation"] == id,
                "ack mismatch",
            )?;
        }
        journal.state(&id, "acknowledged", &meta)?;
        parent = committed["child"].clone();
        b = committed["b"].clone();
        rounds.push(json!({"round":epoch,"operation":id,"child":parent,"training_ms":committed["training_ms"],"round_ms":committed["round_ms"]}));
    }
    local.call(json!({"op":"stop"}))?;
    if let Some(link) = remote {
        link.call(json!({"op":"stop"}))?;
    }
    Ok(
        json!({"rounds":rounds,"replayed":replayed,"load_ms":loaded,"base_measured":!base_grade.is_null(),"elapsed_ms":start.elapsed().as_millis()}),
    )
}
pub(super) fn ack(dir: &Path, q: &Value) -> io::Result<Value> {
    let op = string(q, "operation")?;
    let child = string(q, "child")?;
    ensure(
        [op, child]
            .iter()
            .all(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            && num(q, "round")? < 2,
        "unknown ACK",
    )?;
    publish_once(dir, &format!("ack-{op}.json"), q)?;
    Ok(q.clone())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn worker_receipt_replay_rejects_conflict() {
        let d = tempfile::tempdir().unwrap();
        let mut a = json!({"operation":"a".repeat(64),"child":"b".repeat(64),"round":1});
        assert_eq!(ack(d.path(), &a).unwrap(), ack(d.path(), &a).unwrap());
        a["child"] = json!("c".repeat(64));
        assert!(ack(d.path(), &a).is_err());
    }
    #[test]
    fn checks_shape_weight_float_and_order() {
        let x = 1.0_f32.to_le_bytes().repeat(N);
        let y = (-1.0_f32).to_le_bytes().repeat(N);
        let z = merge(&x, &y, 1, 3).unwrap();
        assert_eq!(z, (-0.5_f32).to_le_bytes().repeat(N));
        assert!(merge(&x, &y, 0, 1).is_err());
        assert!(merge(&x[1..], &y, 1, 1).is_err());
        assert!(merge(&x, &f32::NAN.to_le_bytes().repeat(N), 1, 1).is_err());
    }
    #[test]
    fn crash_after_commit_replays_once() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("journal");
        let item = json!({"operation":"a","parent":"genesis","child":"first"});
        let mut j = Journal::open(&path).unwrap();
        j.state("a", "training", &item).unwrap();
        assert!(j.read("a", "genesis").unwrap().is_none());
        j.commit("a", "genesis", &item).unwrap();
        drop(j);
        let mut j = Journal::open(&path).unwrap();
        assert!(j.read("a", "stale").is_err());
        assert_eq!(j.read("a", "genesis").unwrap().unwrap(), item);
        assert!(j.commit("a", "genesis", &item).is_err());
        j.db.execute("UPDATE committed SET body=x'00'", []).unwrap();
        assert!(j.read("a", "genesis").is_err());
    }
}
