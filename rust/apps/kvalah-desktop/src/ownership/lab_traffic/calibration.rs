use super::{Directory, FILE, LIMIT, Ledger, denied, transaction_at};
use crate::memory_evidence::{read_member, string_map};
use kvalah_protocol::hash::{sha256, sha256_reader};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::Path,
    time::Instant,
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
const JOURNAL: &str = "TRANSITIONS.json";

struct Transition {
    event: &'static str,
    day: u32,
    before: &'static str,
    after: &'static str,
    denied: bool,
}

const TRANSITIONS: [Transition; 7] = [
    Transition {
        event: "backward-day",
        day: DAY - 1,
        before: INITIAL,
        after: BACKWARD,
        denied: true,
    },
    Transition {
        event: "forward-roll",
        day: DAY + 1,
        before: INITIAL,
        after: FORWARD,
        denied: false,
    },
    Transition {
        event: "restart",
        day: DAY + 1,
        before: FORWARD,
        after: RESTART,
        denied: false,
    },
    Transition {
        event: "lot-rejected",
        day: DAY + 1,
        before: RESTART,
        after: REJECTED,
        denied: true,
    },
    Transition {
        event: "zero-wire",
        day: DAY + 1,
        before: REJECTED,
        after: ZERO,
        denied: false,
    },
    Transition {
        event: "duplicate-receipt",
        day: DAY + 1,
        before: ZERO,
        after: DUPLICATE,
        denied: false,
    },
    Transition {
        event: "unknown-wire",
        day: DAY + 1,
        before: INITIAL,
        after: UNKNOWN,
        denied: false,
    },
];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct JournalRow {
    event: String,
    day: u32,
    sequence: usize,
    before: String,
    after: String,
    before_sha256: String,
    after_sha256: String,
    rejected: bool,
    observed_ns: u64,
}

fn ledger_digest(value: &Value) -> io::Result<&str> {
    value["ledger_sha256"].as_str().ok_or_else(denied)
}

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
    let started = Instant::now();
    let prior_day = DAY - 1;
    let next_day = DAY + 1;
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
    let mut journal = Vec::new();
    let mut record = |event, day, before: &Value, after: &Value, rejected| {
        let sequence = journal.len();
        let plan = TRANSITIONS
            .get(sequence)
            .filter(|row| row.event == event && row.day == day)
            .ok_or_else(denied)?;
        journal.push(JournalRow {
            sequence,
            event: plan.event.into(),
            day,
            before: plan.before.into(),
            after: plan.after.into(),
            before_sha256: ledger_digest(before)?.into(),
            after_sha256: ledger_digest(after)?.into(),
            rejected,
            observed_ns: started
                .elapsed()
                .as_nanos()
                .try_into()
                .map_err(io::Error::other)?,
        });
        if !matches!(event, "zero-wire" | "unknown-wire") {
            samples.push(json!({"event":event,"before":before,"after":after,"rejected":rejected}));
        }
        Ok::<_, io::Error>(())
    };

    setup(&open()?)?;
    let initial = snapshot(INITIAL)?;
    let rejected = transaction_at(&open()?, || Ok(prior_day), |_| Ok(())).is_err();
    let backward = snapshot(BACKWARD)?;
    if !rejected || backward != initial {
        return Err(denied());
    }
    record("backward-day", prior_day, &initial, &backward, rejected)?;

    transaction_at(&open()?, || Ok(next_day), |_| Ok(()))?;
    let rolled = snapshot(FORWARD)?;
    if rolled["day"] != DAY + 1 || rolled["open_bytes"] != BOUND || rolled["charged_bytes"] != BOUND
    {
        return Err(denied());
    }
    record("forward-roll", next_day, &initial, &rolled, false)?;

    let restarted = snapshot(RESTART)?;
    if restarted != rolled {
        return Err(denied());
    }
    record("restart", next_day, &rolled, &restarted, false)?;

    let rejected = transaction_at(
        &open()?,
        || Ok(next_day),
        |ledger| ledger.reserve_exact(BOUND, &[("other-role-a", 1), ("other-role-b", 1)]),
    )
    .is_err();
    let after_rejected = snapshot(REJECTED)?;
    if !rejected || after_rejected != restarted {
        return Err(denied());
    }
    record(
        "lot-rejected",
        next_day,
        &restarted,
        &after_rejected,
        rejected,
    )?;

    complete(&open()?, next_day, Some(0))?;
    let zero_wire = snapshot(ZERO)?;
    record("zero-wire", next_day, &after_rejected, &zero_wire, false)?;
    complete(&open()?, next_day, Some(0))?;
    let duplicate = snapshot(DUPLICATE)?;
    if duplicate != zero_wire
        || duplicate["open_reservations"] != 0
        || duplicate["charged_bytes"] != 0
    {
        return Err(denied());
    }
    record("duplicate-receipt", next_day, &zero_wire, &duplicate, false)?;

    let uncertain_root = tempfile::tempdir()?;
    let uncertain = Directory::open(uncertain_root.path()).map_err(io::Error::other)?;
    setup(&uncertain)?;
    let unknown_before = capture(&uncertain, None, INITIAL)?;
    if unknown_before != initial {
        return Err(denied());
    }
    complete(&uncertain, next_day, None)?;
    let unknown_wire = capture(&uncertain, output, UNKNOWN)?;
    if unknown_wire["open_reservations"] != 0 || unknown_wire["charged_bytes"] != BOUND {
        return Err(denied());
    }
    record(
        "unknown-wire",
        next_day,
        &unknown_before,
        &unknown_wire,
        false,
    )?;
    let raw_journal = serde_json::to_vec(&journal)?;
    if let Some(output) = output {
        output
            .create(JOURNAL, &raw_journal)
            .map_err(io::Error::other)?;
    }

    Ok(json!({
        "schema": 1,
        "kind": ORIGIN,
        "physical_observation": false,
        "fixture_limit_bytes": BOUND,
        "samples": samples,
        "transaction_journal_sha256": sha256(&raw_journal).to_string(),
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
    let mut report = calibrate(output.as_ref())?;
    if output.is_some() {
        let image = fs::File::open(std::env::current_exe()?)?;
        report["collector_sha256"] = json!(sha256_reader(image)?.to_string());
    }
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Anchors {
    origin: String,
    commit: String,
    tree: String,
    collector_sha256: String,
    #[serde(deserialize_with = "string_map")]
    snapshots: BTreeMap<String, String>,
    #[serde(default)]
    journal_sha256: Option<String>,
    #[serde(default)]
    collector_record_sha256: Option<String>,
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
    let transaction_journal_verified = anchors
        .journal_sha256
        .as_ref()
        .map(|pin| {
            let raw = dir
                .read(JOURNAL, LIMIT as u64)
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("primary quota transaction journal missing"))?;
            if sha256(&raw).to_string() != *pin {
                return Err(io::Error::other(
                    "primary quota transaction journal changed",
                ));
            }
            let rows: Vec<JournalRow> = serde_json::from_slice(&raw)?;
            if rows.len() != TRANSITIONS.len()
                || rows
                    .windows(2)
                    .any(|pair| pair[0].observed_ns > pair[1].observed_ns)
            {
                return Err(io::Error::other("primary quota journal sequence differs"));
            }
            for (sequence, (row, plan)) in rows.iter().zip(TRANSITIONS).enumerate() {
                if row.sequence != sequence
                    || row.event != plan.event
                    || row.day != plan.day
                    || row.before != plan.before
                    || row.after != plan.after
                    || row.rejected != plan.denied
                    || row.before_sha256 != ledger_digest(&evidence[plan.before])?
                    || row.after_sha256 != ledger_digest(&evidence[plan.after])?
                {
                    return Err(io::Error::other(format!(
                        "primary quota transaction differs ({})",
                        plan.event
                    )));
                }
            }
            Ok::<_, io::Error>(true)
        })
        .transpose()?
        .unwrap_or(false);
    Ok(json!({
        "kind": ORIGIN,
        "commit": anchors.commit,
        "tree": anchors.tree,
        "collector_sha256": anchors.collector_sha256,
        "fixture_limit_bytes": BOUND,
        "primary_snapshots": evidence,
        "transaction_journal_verified": transaction_journal_verified,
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

pub(super) fn review_campaign(
    directory: &Directory,
    pin: &str,
    scope: &kvalah_memory_lab::campaign_evidence::Scope,
    samples: &Value,
) -> io::Result<()> {
    let raw = directory
        .read("anchors.json", 16 * 1024)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("quota calibration anchors missing"))?;
    if sha256(&raw).to_string() != pin {
        return Err(io::Error::other("quota calibration anchor digest differs"));
    }
    let anchors: Anchors = serde_json::from_slice(&raw)?;
    if anchors.commit != scope.commit
        || anchors.tree != scope.tree
        || anchors.collector_sha256 != scope.desktop
        || anchors.journal_sha256.is_none()
    {
        return Err(io::Error::other(
            "quota calibration describes another build or lacks primary transitions",
        ));
    }
    let actual_collector = collector_record(directory, scope)?;
    if anchors.collector_record_sha256.as_deref() != Some(&actual_collector) {
        return Err(io::Error::other(
            "quota calibration collector record differs from the pinned one",
        ));
    }
    let review = replay(directory, &anchors)?;
    let actual = samples
        .as_array()
        .ok_or_else(|| io::Error::other("quota transition summary missing"))?;
    for expected in campaign_samples(&review) {
        let event = &expected["event"];
        let mut matched = actual.iter().filter(|row| &row["event"] == event);
        if !matched.next().is_some_and(|row| {
            expected
                .as_object()
                .is_some_and(|fields| fields.iter().all(|(key, value)| &row[key] == value))
        }) || matched.next().is_some()
        {
            return Err(io::Error::other(format!(
                "quota claim differs from the original calibrated transition ({event})",
            )));
        }
    }
    Ok(())
}

fn campaign_samples(review: &Value) -> Vec<Value> {
    TRANSITIONS
        .iter()
        .filter(|step| !matches!(step.event, "zero-wire" | "unknown-wire"))
        .map(|step| {
            let before = &review["primary_snapshots"][step.before];
            let after = &review["primary_snapshots"][step.after];
            let mut row = json!({"event":step.event,"before":before["charged_bytes"],
                "after":after["charged_bytes"],"bound":BOUND});
            if step.event == "forward-roll" {
                row["open_before"] = before["open_bytes"].clone();
                row["open_after"] = after["open_bytes"].clone();
                row["day_before"] = before["day"].clone();
                row["day_after"] = after["day"].clone();
            } else if step.denied {
                row["denied_bytes"] = json!(0);
            }
            row
        })
        .collect()
}

pub(super) fn collect_campaign(
    directory: &Directory,
    scope: &kvalah_memory_lab::campaign_evidence::Scope,
) -> io::Result<(String, Vec<Value>)> {
    let pin = |name| -> io::Result<String> {
        let bytes = directory
            .read(name, LIMIT as u64)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::other(format!("quota calibration source is missing ({name})"))
            })?;
        Ok(sha256(&bytes).to_string())
    };
    let snapshots = [
        INITIAL, BACKWARD, FORWARD, RESTART, REJECTED, ZERO, DUPLICATE, UNKNOWN,
    ]
    .into_iter()
    .map(|name| Ok((name.into(), pin(name)?)))
    .collect::<io::Result<_>>()?;
    let anchors = Anchors {
        origin: ORIGIN.into(),
        commit: scope.commit.clone(),
        tree: scope.tree.clone(),
        collector_sha256: scope.desktop.clone(),
        snapshots,
        journal_sha256: Some(pin(JOURNAL)?),
        collector_record_sha256: Some(collector_record(directory, scope)?),
    };
    let review = replay(directory, &anchors)?;
    let raw = serde_json::to_vec(&anchors)?;
    match directory
        .read("anchors.json", 16 * 1024)
        .map_err(io::Error::other)?
    {
        Some(prior) if prior == raw => (),
        Some(_) => {
            return Err(io::Error::other(
                "quota calibration already has different anchors",
            ));
        }
        None => directory
            .create("anchors.json", &raw)
            .map_err(io::Error::other)?,
    }
    Ok((sha256(&raw).to_string(), campaign_samples(&review)))
}

fn collector_record(
    directory: &Directory,
    scope: &kvalah_memory_lab::campaign_evidence::Scope,
) -> io::Result<String> {
    let raw = directory
        .read("CALIBRATION.json", LIMIT as u64)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("original quota calibration collector record missing"))?;
    let report: Value = serde_json::from_slice(&raw)?;
    if report["schema"] != 1
        || report["kind"] != ORIGIN
        || report["physical_observation"] != false
        || report["collector_sha256"] != scope.desktop
    {
        return Err(io::Error::other(
            "quota calibration collector record has a different executable or scope",
        ));
    }
    Ok(sha256(&raw).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvalah_memory_lab::{campaign_evidence::Scope, campaign_readiness::PROTOCOL_DOCUMENT};

    #[test]
    fn campaign_samples_are_derived_from_the_original_calibration() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let dir = Directory::open(home.path()).map_err(io::Error::other)?;
        let mut scope = Scope {
            commit: "1".repeat(40),
            tree: "2".repeat(40),
            desktop: "3".repeat(64),
            helper: "4".repeat(64),
            protocol: PROTOCOL_DOCUMENT.into(),
        };
        let mut report = calibrate(Some(&dir))?;
        report["collector_sha256"] = json!(scope.desktop);
        dir.create("CALIBRATION.json", &serde_json::to_vec(&report)?)
            .map_err(io::Error::other)?;
        let (pin, samples) = collect_campaign(&dir, &scope)?;
        let mut samples = Value::Array(samples);
        review_campaign(&dir, &pin, &scope, &samples)?;
        samples[0]["denied_bytes"] = json!(1);
        assert!(review_campaign(&dir, &pin, &scope, &samples).is_err());
        scope.desktop = "a".repeat(64);
        assert!(collect_campaign(&dir, &scope).is_err());
        Ok(())
    }
}
