//! Bounded offline lab reducer for a single from-scratch synchronous SGD step.
//! Source transport and enrollment are out of scope. Each supplied file must
//! already have been received over an approved channel from its assigned slot.
//! Usage: scratch042 PARENT.json EXPECTED_DIGEST CHILD.json G0.json [G1.json [G2.json]]
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

const PARAMS: usize = 128 * 1024 + 1024 * 1024 + 1024 * 32;
const MAX_FILE: u64 = 7_000_000;
const SCHEMA: &str = "kvalah-scratch/042-copy4-sgd-v1";
const STEPS: usize = 4;
const BATCH: usize = 96;

// Alphabetical fields match Python's canonical compact JSON. The digest covers
// metadata, ordered receipts and the complete little-endian FP32 payload.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    begin: usize,
    count: usize,
    kind: String,
    members: usize,
    parent: String,
    payload: String,
    receipts: Vec<String>,
    round: usize,
    schema: String,
    slot: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Packet {
    body: Body,
    digest: String,
}

fn require(condition: bool) -> io::Result<()> {
    condition
        .then_some(())
        .ok_or_else(|| io::Error::other("invalid scratch checkpoint or contribution"))
}

fn pin(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn hash(body: &Body) -> io::Result<String> {
    let mut result = String::with_capacity(64);
    for b in digest(&SHA256, &serde_json::to_vec(body)?).as_ref() {
        write!(result, "{b:02x}").map_err(io::Error::other)?;
    }
    Ok(result)
}

fn load(file: &Path) -> io::Result<Packet> {
    let mut data = vec![];
    let input = File::open(file)?;
    require(input.metadata()?.is_file())?;
    input.take(MAX_FILE + 1).read_to_end(&mut data)?;
    require(data.len() as u64 <= MAX_FILE)?;
    let packet: Packet = serde_json::from_slice(&data)?;
    let b = &packet.body;
    require(
        b.schema == SCHEMA
            && b.round <= STEPS
            && b.members <= 3
            && b.receipts.len() <= 3
            && b.receipts.iter().all(|h| pin(h))
            && hash(b)? == packet.digest,
    )?;
    Ok(packet)
}

fn decode(packet: &Packet) -> io::Result<Vec<f32>> {
    let bytes = STANDARD
        .decode(&packet.body.payload)
        .map_err(io::Error::other)?;
    require(bytes.len() == PARAMS * 4)?;
    let mut out = Vec::with_capacity(PARAMS);
    for &chunk in bytes.as_chunks::<4>().0 {
        let v = f32::from_le_bytes(chunk);
        require(v.is_finite() && v.abs() <= 8.0)?;
        out.push(v);
    }
    Ok(out)
}

fn ranges(n: usize) -> io::Result<&'static [(usize, usize)]> {
    match n {
        1 => Ok(&[(0, 96)]),
        2 => Ok(&[(0, 64), (64, 32)]),
        3 => Ok(&[(0, 48), (48, 32), (80, 16)]),
        _ => Err(io::Error::other(
            "expected one to three complete contributions",
        )),
    }
}

fn check_parent(p: &Packet, expected: &str) -> io::Result<()> {
    let body = &p.body;
    require(
        p.digest == expected
            && body.kind == "checkpoint"
            && body.round < STEPS
            && body.slot == 0
            && body.begin == 0
            && body.count == 0
            && if body.round == 0 {
                body.parent.is_empty() && body.receipts.is_empty() && body.members == 0
            } else {
                pin(&body.parent) && body.members > 0 && body.members == body.receipts.len()
            },
    )
}

fn check_shard(parent: &Packet, grad: &Body, members: usize, slot: usize) -> io::Result<()> {
    let plan = ranges(members)?;
    require(
        grad.kind == "gradient"
            && grad.members == members
            && grad.slot == slot
            && grad.round == parent.body.round
            && grad.parent == parent.digest
            && grad.receipts.is_empty()
            && plan.get(slot) == Some(&(grad.begin, grad.count)),
    )
}

// The worker computes the mean gradient at one immutable parent. Accumulate
// each local mean in sample proportion, then take ONE SGD step with lr = 1.
fn update(mut parent: Vec<f32>, gradients: Vec<(usize, Vec<f32>)>) -> io::Result<Vec<f32>> {
    let plan = ranges(gradients.len())?;
    let mut sums = vec![0f64; parent.len()];
    for ((count, values), &(_, expected)) in gradients.into_iter().zip(plan) {
        require(values.len() == parent.len() && count == expected)?;
        for (sum, v) in sums.iter_mut().zip(values) {
            *sum += f64::from(v) * count as f64;
        }
    }
    for (p, sum) in parent.iter_mut().zip(sums) {
        let next = (f64::from(*p) - sum / BATCH as f64) as f32;
        require(next.is_finite() && next.abs() <= 8.)?;
        *p = next;
    }
    Ok(parent)
}

fn publish(path: &Path, child: &Packet) -> io::Result<bool> {
    if path.try_exists()? {
        require(load(path)?.digest == child.digest)?;
        return Ok(true);
    }
    let dir = path
        .parent()
        .filter(|x| !x.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, child)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(path) {
        Ok(_) => Ok(false),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
            require(load(path)?.digest == child.digest)?;
            Ok(true)
        }
        Err(e) => Err(e.error),
    }
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    require((4..=6).contains(&args.len()))?;
    let parent = load(Path::new(&args[0]))?;
    check_parent(&parent, args[1].to_str().unwrap_or_default())?;
    let members = args.len() - 3;
    let mut receipts = Vec::new();
    let mut gradients = Vec::new();
    for (slot, path) in args[3..].iter().enumerate() {
        let packet = load(Path::new(path))?;
        check_shard(&parent, &packet.body, members, slot)?;
        gradients.push((packet.body.count, decode(&packet)?));
        receipts.push(packet.digest);
    }
    let next = update(decode(&parent)?, gradients)?;
    let payload: Vec<u8> = next.into_iter().flat_map(f32::to_le_bytes).collect();
    let body = Body {
        begin: 0,
        count: 0,
        kind: "checkpoint".into(),
        members,
        parent: parent.digest,
        payload: STANDARD.encode(payload),
        receipts,
        round: parent.body.round + 1,
        schema: SCHEMA.into(),
        slot: 0,
    };
    let child = Packet {
        digest: hash(&body)?,
        body,
    };
    let replay = publish(Path::new(&args[2]), &child)?;
    println!(
        "{}",
        json!({"round":child.body.round,"members":members,"parent":child.body.parent,
        "digest":child.digest,"parameters":PARAMS,"receipts":child.body.receipts,"replay":replay})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_weighted_sync_sgd_and_complete_barrier() {
        let one = update(vec![1.0], vec![(96, vec![0.5])]).unwrap();
        let two = update(vec![1.0], vec![(64, vec![0.75]), (32, vec![0.])]).unwrap();
        let three = update(
            vec![1.0],
            vec![(48, vec![0.]), (32, vec![1.]), (16, vec![1.])],
        )
        .unwrap();
        assert_eq!(one, vec![0.5]);
        assert_eq!(one, two);
        assert_eq!(two, three);
        assert!(update(vec![0.], vec![(64, vec![0.])]).is_err());
        assert!(update(vec![0.], vec![(96, vec![f32::NAN])]).is_err());
        assert!(update(vec![0.], vec![(96, vec![])]).is_err());
    }

    fn fixture() -> Packet {
        let body = Body {
            begin: 0,
            count: 0,
            kind: "checkpoint".into(),
            members: 0,
            parent: String::new(),
            payload: String::new(),
            receipts: vec![],
            round: 0,
            schema: SCHEMA.into(),
            slot: 0,
        };
        Packet {
            digest: hash(&body).unwrap(),
            body,
        }
    }

    #[test]
    fn stale_parent_slot_and_assignment_fail_closed() {
        let p = fixture();
        check_parent(&p, &p.digest).unwrap();
        assert!(check_parent(&p, "stale").is_err());
        let mut g = fixture().body;
        g.kind = "gradient".into();
        g.parent = p.digest.clone();
        g.members = 2;
        g.count = 64;
        check_shard(&p, &g, 2, 0).unwrap();
        assert!(check_shard(&p, &g, 2, 1).is_err());
        assert!(check_shard(&p, &g, 1, 0).is_err());
        g.round = 1;
        assert!(check_shard(&p, &g, 2, 0).is_err());
        g.round = 0;
        g.parent.clear();
        assert!(check_shard(&p, &g, 2, 0).is_err());
    }

    #[test]
    fn matching_replay_is_idempotent_and_conflict_is_terminal() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("candidate.json");
        let p = fixture();
        assert!(!publish(&path, &p).unwrap());
        assert!(publish(&path, &p).unwrap());
        let mut wrong = fixture();
        wrong.body.round = 1;
        wrong.digest = hash(&wrong.body).unwrap();
        assert!(publish(&path, &wrong).is_err());
        assert_eq!(load(&path).unwrap().digest, p.digest);
    }
}
