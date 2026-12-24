//! Offline accounting from attributed receipts for the existing Offload study.

use crate::{hash, hex, pilot_score::parse_unique_json};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    io::{self, BufRead},
};

const PAIR: [&str; 2] = ["baseline", "variant"];
const INPUT: [&str; 7] = [
    "source",
    "schema",
    "arguments",
    "response",
    "verification",
    "retry",
    "other",
];
const LOCAL: [&str; 3] = ["calls", "input", "output"];
const VOLUME: [&str; 6] = [
    "wireBytes",
    "handoffs",
    "retryCount",
    "verificationCalls",
    "structuredBytes",
    "textBytes",
];
const ARMS: &str = "ABCDE";
const ORDERS: [&str; 5] = ["ABDEC", "BCEAD", "CDABE", "DEBCA", "EACDB"];
type Counters = BTreeMap<String, u128>;

fn require(condition: bool, reason: &'static str) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, reason))
    }
}

fn text<'a>(row: &'a Value, name: &str) -> io::Result<&'a str> {
    row[name].as_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid or missing {name}"),
        )
    })
}

fn counter(value: &Value) -> io::Result<u128> {
    value
        .as_u64()
        .filter(|&n| n < (1 << 53))
        .map(u128::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid counter"))
}

fn digest(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'a'..=b'f' | b'0'..=b'9'))
}

fn digest_text(text: &str) -> String {
    hex(&hash(text.as_bytes()))
}

fn fields(value: &Value, expected: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == expected.len() && expected.iter().all(|name| object.contains_key(*name))
    })
}

fn turns(row: &Value) -> io::Result<&[Value]> {
    row["turns"]
        .as_array()
        .map(Vec::as_slice)
        .filter(|turns| !turns.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "incomplete accounting"))
}

fn tally(values: &mut Counters, key: &str, add: u128) {
    *values.entry(key.to_owned()).or_default() += add;
}

fn difference(baseline: u128, variant: u128) -> io::Result<i128> {
    let difference = i128::try_from(baseline.abs_diff(variant)).map_err(io::Error::other)?;
    Ok(if baseline >= variant {
        difference
    } else {
        -difference
    })
}

fn origin(row: &Value) -> io::Result<&str> {
    let kind = text(row, "kind")?;
    require(
        matches!(kind, "synthetic" | "usage"),
        "invalid receipt origin",
    )?;
    Ok(kind)
}

fn measure_arm<'a>(
    row: &'a Value,
    arm: &str,
    receipts: &mut BTreeSet<&'a str>,
) -> io::Result<Counters> {
    let mut totals = Counters::new();
    let local = &row["local"];
    require(fields(local, &LOCAL), "incomplete local accounting")?;
    let mut local_total = 0;
    for key in LOCAL {
        let value = counter(&local[key])?;
        local_total += value;
        tally(&mut totals, &format!("local_{key}"), value);
    }
    tally(&mut totals, "wallMs", counter(&row["wallMs"])?);
    for turn in turns(row)? {
        let receipt = text(turn, "receipt")?;
        require(
            digest(receipt) && receipts.insert(receipt),
            "invalid or repeated receipt",
        )?;
        let input = counter(&turn["input"])?;
        let cached = counter(&turn["cached"])?;
        let output = counter(&turn["output"])?;
        let parts = &turn["breakdown"];
        require(
            cached <= input && fields(parts, &INPUT),
            "cached subset or categories",
        )?;
        let mut partition = 0;
        for key in INPUT {
            let value = counter(&parts[key])?;
            partition += value;
            tally(&mut totals, key, value);
        }
        require(partition == input, "input partition mismatch")?;
        for (key, value) in [
            ("input", input),
            ("cached", cached),
            ("uncached", input - cached),
            ("output", output),
            ("turns", 1),
        ] {
            tally(&mut totals, key, value);
        }
    }
    if arm == "baseline" {
        require(totals["source"] > 0 && local_total == 0, "invalid baseline")?;
    } else {
        require(
            totals["arguments"] > 0 && totals["response"] > 0,
            "missing tool exchange",
        )?;
    }
    Ok(totals)
}

struct Trial<'a> {
    order: &'a str,
    identity: [&'a str; 3],
    quality: &'a str,
    counters: Counters,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Pair {
    pair: String,
    order: String,
    correct_both: bool,
    quality: [String; 2],
    baseline: Counters,
    variant: Counters,
    baseline_minus_variant: BTreeMap<String, i128>,
}

#[derive(Serialize)]
pub struct Paired {
    status: &'static str,
    pairs: usize,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    totals: BTreeMap<&'static str, Counters>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    quality: BTreeMap<&'static str, Counters>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    results: Vec<Pair>,
}

// Use the first occurrence of a pair as its position in the report.
fn insert_group<'a, T: Default>(
    key: &'a str,
    indices: &mut BTreeMap<&'a str, usize>,
    groups: &mut Vec<(&'a str, T)>,
) -> usize {
    match indices.entry(key) {
        Entry::Occupied(index) => *index.get(),
        Entry::Vacant(index) => {
            let at = groups.len();
            groups.push((key, T::default()));
            *index.insert(at)
        }
    }
}

pub fn measure(rows: &[Value]) -> io::Result<Paired> {
    let mut receipts = BTreeSet::new();
    let mut indices = BTreeMap::new();
    let mut groups: Vec<(&str, [Option<Trial<'_>>; 2])> = Vec::new();
    let mut previous_kind = None;
    for row in rows {
        let key = text(row, "pair")?;
        require(
            (1..=80).contains(&key.len())
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
            "invalid pair",
        )?;
        let arm = text(row, "arm")?;
        let index = PAIR
            .iter()
            .position(|&name| name == arm)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid arm"))?;
        let at = insert_group(key, &mut indices, &mut groups);
        require(groups[at].1[index].is_none(), "duplicate arm")?;
        let kind = origin(row)?;
        require(
            previous_kind.is_none_or(|previous| previous == kind),
            "mixed usage and fixtures",
        )?;
        previous_kind = Some(kind);
        let quality = text(row, "quality")?;
        require(
            matches!(quality, "correct" | "incorrect" | "abstained"),
            "unknown verdict",
        )?;
        let order = text(row, "order")?;
        require(matches!(order, "AB" | "BA"), "invalid order")?;
        let identity = [
            text(row, "snapshot")?,
            text(row, "task")?,
            text(row, "configuration")?,
        ];
        require(identity.iter().all(|name| digest(name)), "missing SHA-256")?;
        let counters = measure_arm(row, arm, &mut receipts)?;
        groups[at].1[index] = Some(Trial {
            order,
            identity,
            quality,
            counters,
        });
    }
    let status = match previous_kind {
        Some("synthetic") => "SYNTHETIC",
        Some(_) => "REPORTED_USAGE",
        None => "NOT_MEASURED",
    };
    let mut totals = BTreeMap::<_, Counters>::new();
    let mut quality = BTreeMap::<_, Counters>::new();
    let mut results = Vec::new();
    for (key, arms) in groups {
        let [Some(a), Some(b)] = arms else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete pair",
            ));
        };
        require(
            a.identity == b.identity && a.order == b.order,
            "different source, task, settings, or order",
        )?;
        for (name, trial) in PAIR.into_iter().zip([&a, &b]) {
            tally(quality.entry(name).or_default(), trial.quality, 1);
            for (key, value) in &trial.counters {
                tally(totals.entry(name).or_default(), key, *value);
            }
        }
        let delta = a
            .counters
            .iter()
            .map(|(key, &amount)| Ok((key.clone(), difference(amount, b.counters[key])?)))
            .collect::<io::Result<_>>()?;
        results.push(Pair {
            pair: key.to_owned(),
            order: a.order.to_owned(),
            correct_both: a.quality == "correct" && b.quality == "correct",
            quality: [a.quality.to_owned(), b.quality.to_owned()],
            baseline: a.counters,
            variant: b.counters,
            baseline_minus_variant: delta,
        });
    }
    Ok(Paired {
        status,
        pairs: results.len(),
        totals,
        quality,
        results,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Study {
    status: &'static str,
    cohorts: usize,
    traffic: BTreeMap<char, Counters>,
    comparisons_with_a: BTreeMap<char, Paired>,
    avoided_local_calls_vs_d: BTreeMap<char, i128>,
}

pub fn study(rows: &[Value]) -> io::Result<Study> {
    let mut indices = BTreeMap::new();
    let mut groups: Vec<(&str, [Option<&Value>; 5])> = Vec::new();
    let mut origins = BTreeSet::new();
    let mut receipts = BTreeSet::new();
    let mut traffic = BTreeMap::<char, Counters>::new();
    for row in rows {
        let arm = text(row, "arm")?;
        let order = text(row, "order")?;
        let ordered: BTreeSet<_> = order.chars().collect();
        require(
            arm.len() == 1
                && ARMS.contains(arm)
                && order.len() == 5
                && ordered.iter().copied().eq(ARMS.chars()),
            "arm or ordering",
        )?;
        let index = ARMS.find(arm).expect("checked arm");
        let group = insert_group(text(row, "pair")?, &mut indices, &mut groups);
        require(
            groups[group].1[index].replace(row).is_none(),
            "duplicate trial",
        )?;
        origins.insert(origin(row)?);
        for turn in turns(row)? {
            let receipt = text(turn, "receipt")?;
            require(receipts.insert(receipt), "cross-arm receipt replay")?;
        }
        let volume = traffic.entry(char::from(arm.as_bytes()[0])).or_default();
        for field in VOLUME {
            tally(volume, field, counter(&row[field])?);
        }
        require(
            counter(&row["structuredBytes"])? + counter(&row["textBytes"])?
                <= counter(&row["wireBytes"])?,
            "invalid framing",
        )?;
    }
    require(
        origins.len() == 1 && !groups.is_empty(),
        "missing or mixed receipt origins",
    )?;
    require(
        groups
            .iter()
            .all(|(_, arms)| arms.iter().all(Option::is_some)),
        "missing trial",
    )?;
    let mut comparisons_with_a = BTreeMap::new();
    for (index, arm) in ARMS.chars().enumerate().skip(1) {
        let mut comparisons = Vec::new();
        for (_, group) in &groups {
            let a = group[0].expect("checked group");
            let b = group[index].expect("checked group");
            let order = text(a, "order")?;
            require(text(b, "order")? == order, "mismatched trial order")?;
            let pair_order = if order.find('A') < order.find(arm) {
                "AB"
            } else {
                "BA"
            };
            for (row, role) in [a, b].into_iter().zip(PAIR) {
                let mut row = row.clone();
                row["order"] = Value::from(pair_order);
                row["arm"] = Value::from(role);
                comparisons.push(row);
            }
        }
        comparisons_with_a.insert(arm, measure(&comparisons)?);
    }
    let calls = |arm| comparisons_with_a[&arm].totals["variant"]["local_calls"];
    let avoided_local_calls_vs_d = ['B', 'C', 'E']
        .into_iter()
        .map(|arm| Ok((arm, difference(calls('D'), calls(arm))?)))
        .collect::<io::Result<_>>()?;
    Ok(Study {
        status: if origins.contains("synthetic") {
            "CLOUD_TOKEN_SAVINGS_NOT_MEASURED"
        } else {
            "REPORTED_USAGE"
        },
        cohorts: groups.len(),
        traffic,
        comparisons_with_a,
        avoided_local_calls_vs_d,
    })
}

#[derive(Serialize)]
struct PlannedTrial {
    pair: String,
    configuration: String,
    order: String,
    text: String,
    snapshot: String,
    task: String,
    question: String,
    expected: String,
}

#[derive(Serialize)]
pub struct Plan {
    status: &'static str,
    engines: BTreeMap<char, &'static str>,
    trials: Vec<PlannedTrial>,
}

pub fn plan(configuration: &str) -> io::Result<Plan> {
    require(digest(configuration), "configuration SHA")?;
    let trials = ORDERS
        .into_iter()
        .map(str::to_owned)
        .chain(
            ORDERS
                .into_iter()
                .map(|order| order.chars().rev().collect()),
        )
        .enumerate()
        .map(|(index, order)| {
            let title = format!("JP-{}", 411 + index);
            let question = format!("What is the owner of record {title}?");
            let corpus =
                format!("Record {title}0 owner: Quinn.\nRecord {title} owner: North{index}.\n");
            PlannedTrial {
                pair: format!("economy-{index}"),
                configuration: configuration.to_owned(),
                order,
                snapshot: digest_text(&corpus),
                task: digest_text(&question),
                text: corpus,
                question,
                expected: format!("Record {title} owner: North{index}."),
            }
        })
        .collect();
    Ok(Plan {
        status: "NOT_MEASURED",
        engines: ARMS
            .chars()
            .zip([
                "raw source",
                "local paths",
                "symbolic",
                "local model",
                "remote",
            ])
            .collect(),
        trials,
    })
}

pub fn review(configuration: &str, rows: &[Value]) -> io::Result<Study> {
    let plan = plan(configuration)?;
    let expected = plan
        .trials
        .iter()
        .flat_map(|trial| trial.order.chars().map(move |arm| (trial, arm)));
    require(
        rows.len() == plan.trials.len() * ARMS.len(),
        "requires 50 measured trials",
    )?;
    for ((trial, arm), row) in expected.zip(rows) {
        let mut arm_text = [0; 4];
        require(
            row["arm"].as_str() == Some(arm.encode_utf8(&mut arm_text))
                && row["pair"] == trial.pair
                && row["order"] == trial.order
                && row["snapshot"] == trial.snapshot
                && row["task"] == trial.task
                && row["configuration"] == trial.configuration,
            "trial drift",
        )?;
        require(row["kind"] == "usage", "missing provider usage")?;
        require(
            row["quality"] != "correct" || row["answerSha"] == digest_text(&trial.expected),
            "wrong answer marked correct",
        )?;
    }
    study(rows)
}

pub fn read_rows(reader: impl BufRead, skip_blank: bool) -> io::Result<Vec<Value>> {
    reader
        .lines()
        .map(|line| {
            let line = line?;
            if skip_blank && line.trim().is_empty() {
                Ok(None)
            } else {
                parse_unique_json(line.as_bytes()).map(Some)
            }
        })
        .filter_map(Result::transpose)
        .collect()
}

#[cfg(test)]
mod tests;
