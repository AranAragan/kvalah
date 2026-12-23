use super::{Directory, FILE, LIMIT, Ledger, denied, transaction_at};
use crate::memory_evidence::{read_member, string_map};
use kvalah_protocol::hash::sha256;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::Path,
};

const BOUND: u64 = 1_846_033;
const DAY: u32 = 20_808;
const OP: &str = "quota-calibration";
const ORIGIN: &str = "isolated_quota_calibration";
const INITIAL: &str = "initial.json";
const BACKWARD: &str = "backward-day.json";
const FORWARD: &str = "forward-roll.json";
const RESTART: &str = "restart.json";
const REJECTED: &str = "lot-rejected.json";
const ZERO: &str = "zero-wire.json";
const DUPLICATE: &str = "duplicate-receipt.json";
const UNKNOWN: &str = "unknown-wire.json";

fn summary(raw: &[u8], ledger: &Ledger) -> io::Result<Value> {
    let mut pending = ledger
        .operations
        .values()
        .filter(|charge| charge.settled.is_none());
    let open_bytes = pending.try_fold(0_u64, |sum, charge| {
        sum.checked_add(charge.reserved).ok_or_else(denied)
    })?;
    Ok(serde_json::json!({
        "day": ledger.day,
        "charged_bytes": ledger.charged()?,
        "open_bytes": open_bytes,
        "open_reservations": ledger.operations.values().filter(|item|item.settled.is_none()).count(),
        "ledger_sha256": sha256(raw).to_string(),
    }))
}

fn capture(root: &Directory, output: Option<&Directory>, member: &str) -> io::Result<Value> {
    let raw = root
        .read(FILE, LIMIT as u64)
        .map_err(io::Error::other)?
        .ok_or_else(denied)?;
    let state: Ledger = serde_json::from_slice(&raw)?;
    let snapshot = summary(&raw, &state)?;
    if let Some(output) = output {
        output.create(member, &raw).map_err(io::Error::other)?;
    }
    Ok(snapshot)
}

/// Exercise real ledger transitions with an isolated clock and fresh temporary profiles.
fn calibrate(output: Option<&Directory>) -> io::Result<Value> {
    let private = tempfile::tempdir()?;
    let open = || Directory::open(private.path()).map_err(io::Error::other);
    let complete = |root: &Directory, day, actual| {
        transaction_at(root, || Ok(day), |ledger| ledger.finish(OP, actual))
    };
    let setup = |root: &Directory| {
        transaction_at(
            root,
            || Ok(DAY),
            |ledger| ledger.reserve_exact(BOUND, &[(OP, BOUND)]),
        )
    };
    let snapshot = |member| capture(&open()?, output, member);
    let mut samples = Vec::new();
    let mut record = |event, before, after, rejected| {
        samples.push(json!({"event":event,"before":before,"after":after,"rejected":rejected}));
    };

    setup(&open()?)?;
    let initial = snapshot(INITIAL)?;
    let rejected = transaction_at(&open()?, || Ok(DAY - 1), |_| Ok(())).is_err();
    let backward = snapshot(BACKWARD)?;
    if !rejected || backward != initial {
        return Err(denied());
    }
    record("backward-day", initial.clone(), backward, rejected);

    transaction_at(&open()?, || Ok(DAY + 1), |_| Ok(()))?;
    let rolled = snapshot(FORWARD)?;
    if rolled["day"] != DAY + 1 || rolled["open_bytes"] != BOUND || rolled["charged_bytes"] != BOUND
    {
        return Err(denied());
    }
    record("forward-roll", initial, rolled.clone(), false);

    let restarted = snapshot(RESTART)?;
    if restarted != rolled {
        return Err(denied());
    }
    record("restart", rolled, restarted.clone(), false);

    let rejected = transaction_at(
        &open()?,
        || Ok(DAY + 1),
        |ledger| ledger.reserve_exact(BOUND, &[("other-role-a", 1), ("other-role-b", 1)]),
    )
    .is_err();
    let after_rejected = snapshot(REJECTED)?;
    if !rejected || after_rejected != restarted {
        return Err(denied());
    }
    record("lot-rejected", restarted, after_rejected, rejected);

    complete(&open()?, DAY + 1, Some(0))?;
    let zero_wire = snapshot(ZERO)?;
    complete(&open()?, DAY + 1, Some(0))?;
    let duplicate = snapshot(DUPLICATE)?;
    if duplicate != zero_wire
        || duplicate["open_reservations"] != 0
        || duplicate["charged_bytes"] != 0
    {
        return Err(denied());
    }
    record("duplicate-receipt", zero_wire.clone(), duplicate, false);

    let uncertain_root = tempfile::tempdir()?;
    let uncertain = Directory::open(uncertain_root.path()).map_err(io::Error::other)?;
    setup(&uncertain)?;
    complete(&uncertain, DAY + 1, None)?;
    let unknown_wire = capture(&uncertain, output, UNKNOWN)?;
    if unknown_wire["open_reservations"] != 0 || unknown_wire["charged_bytes"] != BOUND {
        return Err(denied());
    }

    Ok(json!({
        "schema": 1,
        "kind": ORIGIN,
        "physical_observation": false,
        "fixture_limit_bytes": BOUND,
        "samples": samples,
        "simulated_zero_wire": zero_wire,
        "simulated_unknown_wire": unknown_wire,
    }))
}

pub(crate) fn calibration_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let output = match [args.next(), args.next()] {
        [None, None] => None,
        [Some(path), None] => {
            fs::create_dir(&path)?;
            Some(Directory::open(Path::new(&path)).map_err(io::Error::other)?)
        }
        _ => {
            return Err(io::Error::other(
                "expected at most one fresh quota evidence directory",
            ));
        }
    };
    let report = calibrate(output.as_ref())?;
    let bytes = serde_json::to_vec_pretty(&report)?;
    if let Some(output) = output {
        output
            .create("CALIBRATION.json", &bytes)
            .map_err(io::Error::other)?;
    }
    let mut out = io::stdout().lock();
    out.write_all(&bytes)?;
    out.write_all(b"\n")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Anchors {
    origin: String,
    commit: String,
    tree: String,
    collector_sha256: String,
    #[serde(deserialize_with = "string_map")]
    snapshots: BTreeMap<String, String>,
}

fn hex_digest(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_state(
    dir: &Directory,
    anchors: &Anchors,
    member: &str,
    day: u32,
    settled: Option<u64>,
) -> io::Result<Value> {
    let expected = anchors
        .snapshots
        .get(member)
        .ok_or_else(|| io::Error::other(format!("missing pin for quota snapshot {member}")))?;
    let raw = dir
        .read(member, LIMIT as u64)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other(format!("missing primary quota snapshot {member}")))?;
    if expected != &sha256(&raw).to_string() {
        return Err(io::Error::other(format!(
            "quota snapshot hash differs for {member}"
        )));
    }
    let ledger: Ledger = serde_json::from_slice(&raw)?;
    if ledger.day != day
        || ledger.operations.len() != 1
        || !ledger
            .operations
            .get(OP)
            .is_some_and(|operation| operation.reserved == BOUND && operation.settled == settled)
        || serde_json::to_vec(&ledger)? != raw
    {
        return Err(io::Error::other(format!(
            "quota snapshot state differs for {member}"
        )));
    }
    summary(&raw, &ledger)
}

fn replay(dir: &Directory, anchors: &Anchors) -> io::Result<Value> {
    let steps = [
        (INITIAL, DAY, None),
        (BACKWARD, DAY, None),
        (FORWARD, DAY + 1, None),
        (RESTART, DAY + 1, None),
        (REJECTED, DAY + 1, None),
        (ZERO, DAY + 1, Some(0)),
        (DUPLICATE, DAY + 1, Some(0)),
        (UNKNOWN, DAY + 1, Some(BOUND)),
    ];
    if anchors.origin != ORIGIN
        || !hex_digest(&anchors.commit, 40)
        || !hex_digest(&anchors.tree, 40)
        || !hex_digest(&anchors.collector_sha256, 64)
        || anchors.snapshots.len() != steps.len()
    {
        return Err(io::Error::other(
            "quota calibration scope or snapshot roster differs",
        ));
    }
    let evidence: BTreeMap<_, _> = steps
        .into_iter()
        .map(|(name, day, settled)| Ok((name, read_state(dir, anchors, name, day, settled)?)))
        .collect::<io::Result<_>>()?;
    for (prior, after) in [
        (INITIAL, BACKWARD),
        (FORWARD, RESTART),
        (RESTART, REJECTED),
        (ZERO, DUPLICATE),
    ] {
        if evidence[prior] != evidence[after] {
            return Err(io::Error::other(format!(
                "quota transition changed {after}"
            )));
        }
    }
    Ok(json!({
        "kind": ORIGIN,
        "commit": anchors.commit,
        "tree": anchors.tree,
        "collector_sha256": anchors.collector_sha256,
        "fixture_limit_bytes": BOUND,
        "primary_snapshots": evidence,
        "physical_observation": false,
        "quota_gate_credit": false,
    }))
}

pub(crate) fn review_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [Some(dir), Some(input), None] = [args.next(), args.next(), args.next()] else {
        return Err(io::Error::other(
            "expected primary quota snapshots and external anchors",
        ));
    };
    let anchors: Anchors = serde_json::from_slice(&read_member(Path::new(&input), 16 * 1024)?)?;
    let dir = Directory::open(Path::new(&dir)).map_err(io::Error::other)?;
    let report = replay(&dir, &anchors)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}
