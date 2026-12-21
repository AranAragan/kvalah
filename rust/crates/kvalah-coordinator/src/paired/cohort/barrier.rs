//! Independent assignment validation and barrier for variable local Adam trajectories.
use super::*;
use schedule::Recipe;
pub(super) fn counts(q: &Value) -> io::Result<[u64; 3]> {
    Ok(serde_json::from_value(q["steps"].clone())?)
}
pub(super) fn request(
    c: Recipe,
    steps: [u64; 3],
    seed: u64,
    r: u64,
    s: usize,
    parent: &str,
    delta: &Value,
) -> Value {
    let mut q = fit(seed, r, s, parent, delta);
    if steps[s] == 0 {
        q["op"] = json!("skip");
        q["delta"] = Value::Null;
    }
    if c.native {
        q["optimizer"] = json!("adam-v1");
    }
    q["k"] = json!(c.k);
    q["steps"] = json!(steps);
    q
}
pub(super) fn skipped(q: &Value) -> io::Result<Value> {
    Ok(
        json!({"skipped":true,"step":0,"tokens":0,"parent":q["parent"],"shard":q["shard"],"child":digest(&json!(["no-contribution",q]))?}),
    )
}
pub(super) fn assignment(
    dir: &Path,
    id: &str,
    c: Recipe,
    proposal: &Value,
) -> io::Result<([u64; 3], Value)> {
    let name = format!("allocation-{id}.json");
    let existing = kvalah_storage::Directory::open(dir)
        .and_then(|d| d.read(&name, 16384))
        .map_err(io::Error::other)?;
    let v = if let Some(b) = existing {
        let record: Value = serde_json::from_slice(&b)?;
        ensure(
            record["id"] == id && record["hash"] == digest(&record["plan"])?,
            "corrupt allocation",
        )?;
        record["plan"].clone()
    } else {
        publish_once(
            dir,
            &name,
            &json!({"id":id,"hash":digest(proposal)?,"plan":proposal}),
        )?;
        proposal.clone()
    };
    let x = counts(&v)?;
    c.validate(x)?;
    ensure(v["k"] == c.k, "wrong local horizon")?;
    Ok((x, v))
}
pub(super) fn reduce(parts: &[Vec<u8>], steps: [u64; 3]) -> io::Result<Vec<u8>> {
    ensure(
        parts.len() == 3 && steps.iter().all(|n| *n <= 48) && steps[0] > 0,
        "missing assigned shard",
    )?;
    if steps == [steps[0]; 3] {
        return merge(parts);
    }
    let mut sum = vec![0f64; SIZE / 4];
    for (p, n) in parts.iter().zip(steps) {
        if n == 0 {
            ensure(p.is_empty(), "late or unassigned")?;
            continue;
        }
        ensure(p.len() == SIZE, "missing update")?;
        for (v, x) in sum.iter_mut().zip(floats(p)) {
            ensure(x.abs() < 2., "nonfinite or excessive update")?;
            *v += x * (16 * n) as f64;
        }
    }
    let tokens = (16 * steps.iter().sum::<u64>()) as f64;
    Ok(sum
        .into_iter()
        .flat_map(|x| ((x / tokens) as f32).to_le_bytes())
        .collect())
}
type Reply = (Value, Vec<u8>);
fn execute(node: &mut dyn Node, q: &Value, early: bool, clock: Instant) -> io::Result<Reply> {
    let at = Instant::now();
    let mut r = node.call(q.clone())?;
    let elapsed = at.elapsed().as_micros();
    let arrived = clock.elapsed().as_micros();
    let data = if q["op"] == "skip" {
        ensure(r == skipped(q)?, "invalid abstention")?;
        Vec::new()
    } else if early {
        validate(&r, q)?
    } else {
        Vec::new()
    };
    ensure(r.is_object(), "invalid reply")?;
    r["service_us"] = json!(elapsed);
    r["returned_us"] = json!(arrived);
    r["verified_us"] = json!(clock.elapsed().as_micros());
    Ok((r, data))
}
// One in-flight request per participant. Independent verification can finish
// while another device computes. No future parent is guessed or speculated.
pub(super) fn dispatch(
    local: &mut dyn Node,
    links: &mut [Link],
    qs: &[Value],
    early: bool,
    clock: Instant,
) -> io::Result<(Vec<Value>, Vec<Vec<u8>>)> {
    let mut replies = std::thread::scope(|scope| {
        let threads = links
            .iter_mut()
            .zip(&qs[1..])
            .map(|(l, q)| scope.spawn(move || execute(l, q, early, clock)))
            .collect::<Vec<_>>();
        let mut replies = vec![execute(local, &qs[0], early, clock)?];
        for thread in threads {
            replies.push(thread.join().map_err(|_| reject("worker unavailable"))??);
        }
        for q in &qs[replies.len()..] {
            if q["op"] == "skip" {
                replies.push((skipped(q)?, Vec::new()))
            } else {
                replies.push(execute(local, q, early, clock)?)
            }
        }
        Ok::<_, io::Error>(replies)
    })?;
    if !early {
        for ((r, b), q) in replies.iter_mut().zip(qs) {
            if q["op"] != "skip" {
                *b = validate(r, q)?;
                r["verified_us"] = json!(clock.elapsed().as_micros());
            }
        }
    }
    Ok(replies.into_iter().unzip())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn supervised_tokens_are_binding() {
        let a = 1f32.to_le_bytes().repeat(SIZE / 4);
        let b = (-1f32).to_le_bytes().repeat(SIZE / 4);
        let zero = Vec::new();
        let parts = [a.clone(), b.clone(), zero];
        let out = reduce(&parts, [10, 2, 0]).unwrap();
        assert!(floats(&out).all(|x| (x - 2. / 3.).abs() < 1e-7));
        assert!(reduce(&parts, [8, 2, 2]).is_err());
        assert!(reduce(&[a.clone(), b, a], [10, 2, 0]).is_err());
    }
    #[test]
    fn blind_offsets_allow_neither_position_reuse_nor_missing_rows() {
        let ids = (256..288).collect::<Vec<_>>();
        let mut res = vec![Value::Null; 288];
        let mut reply =
            json!({"offset":256,"indices":ids,"answers":vec![vec![31,151645];32],"finite":true});
        collect_answers(&mut res, &reply, 256).unwrap();
        assert!(collect_answers(&mut res, &reply, 256).is_err());
        reply["indices"][0] = json!(288);
        assert!(collect_answers(&mut vec![Value::Null; 288], &reply, 256).is_err());
    }
}
