//! Offline statistical comparison from frozen predictions and independently pinned labels.
use crate::{hash, parse_id, short_pages::PROTOCOL};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, io,
};

const SPLIT: &str = "2640ee16cb90ca9e93a1a0fc38b77446b240753338966c78a4313e7938ca487b";
const ROWS: usize = 128;
const RESAMPLES: usize = 10_000;
const TARGET: [&str; 4] = ["base", "matched", "memory", "permuted"];
const CONTROLS: [&str; 3] = ["base", "permuted", "matched"];

pub enum Member {
    Inputs,
    Donor,
    Target,
    Labels,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lock {
    plan: String,
    split: String,
    donor: String,
    target: String,
}

#[derive(Deserialize)]
struct SplitManifest {
    protocol: String,
    counts: SplitCounts,
}

#[derive(Deserialize)]
struct SplitCounts {
    test: TestPins,
}

#[derive(Deserialize)]
struct TestPins {
    inputs: String,
    labels: String,
}

#[derive(Deserialize)]
struct Question {
    hash: String,
}

#[derive(Deserialize)]
struct Gold {
    hash: String,
    label: u8,
}

type Choices = [u8; ROWS];

#[derive(Serialize)]
struct Accuracy {
    correct: usize,
    accuracy: f64,
    confusion: [[usize; 4]; 4],
}

#[derive(Serialize)]
struct Comparison {
    fixed: usize,
    lost: usize,
    net: i32,
    accuracy_delta: f64,
    paired_95: [f64; 2],
}

#[derive(Serialize)]
struct Elapsed {
    n: usize,
    p50_us: u64,
    p95_us: u64,
}

#[derive(Serialize)]
struct Recovery {
    recovered: usize,
    possible: usize,
}

#[derive(Serialize)]
pub struct Report {
    n: usize,
    pilot_only: bool,
    known_pretraining_overlap: &'static str,
    scores: BTreeMap<&'static str, Accuracy>,
    comparisons: BTreeMap<&'static str, Comparison>,
    recovery: Recovery,
    elapsed_joint_only: BTreeMap<&'static str, Elapsed>,
    pilot_advantage: bool,
    physical_distributed_not_verified_here: bool,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn verified(raw: &[u8], pin: &str) -> io::Result<Value> {
    if hash(raw) != parse_id(pin)? {
        return Err(invalid("frozen pilot evidence digest changed"));
    }
    parse_unique_json(raw)
}

/// Parse evidence without accepting ambiguous duplicate object members.
pub fn parse_unique_json(raw: &[u8]) -> io::Result<Value> {
    let StrictValue(value) = serde_json::from_slice(raw)?;
    Ok(value)
}

// Reject repeated keys even outside the fields used for accounting or scoring.
struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        struct UniqueObject;
        impl<'de> de::Visitor<'de> for UniqueObject {
            type Value = StrictValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON with unique object members")
            }
            fn visit_unit<E: de::Error>(self) -> Result<StrictValue, E> {
                Ok(StrictValue(Value::Null))
            }
            fn visit_bool<E: de::Error>(self, value: bool) -> Result<StrictValue, E> {
                Ok(StrictValue(Value::Bool(value)))
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> Result<StrictValue, E> {
                Ok(StrictValue(value.into()))
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<StrictValue, E> {
                Ok(StrictValue(value.into()))
            }
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<StrictValue, E> {
                let number = serde_json::Number::from_f64(value)
                    .ok_or_else(|| E::custom("non-finite JSON number"))?;
                Ok(StrictValue(number.into()))
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<StrictValue, E> {
                Ok(StrictValue(value.into()))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<StrictValue, A::Error> {
                let mut values = Vec::new();
                while let Some(StrictValue(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(StrictValue(Value::Array(values)))
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<StrictValue, A::Error> {
                let mut values = serde_json::Map::new();
                while let Some((key, StrictValue(value))) = map.next_entry()? {
                    if values.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate JSON object member"));
                    }
                }
                Ok(StrictValue(Value::Object(values)))
            }
        }
        input.deserialize_any(UniqueObject)
    }
}

pub fn evaluate(
    manifest: &[u8],
    lock: &[u8],
    expected_lock: &str,
    mut read: impl FnMut(Member) -> io::Result<Vec<u8>>,
) -> io::Result<Report> {
    let manifest: SplitManifest = serde_json::from_value(verified(manifest, SPLIT)?)?;
    let lock: Lock = serde_json::from_value(verified(lock, expected_lock)?)?;
    if lock.plan != PROTOCOL || manifest.protocol != PROTOCOL || lock.split != "test" {
        return Err(invalid("expected a single frozen test cohort"));
    }
    let pins = manifest.counts.test;
    let inputs: Vec<Question> =
        serde_json::from_value(verified(&read(Member::Inputs)?, &pins.inputs)?)?;
    if inputs.len() != ROWS
        || inputs
            .iter()
            .map(|r| &r.hash)
            .collect::<BTreeSet<_>>()
            .len()
            != ROWS
    {
        return Err(invalid(
            "frozen pilot question roster is incomplete or duplicated",
        ));
    }
    let ([donor], donor_elapsed) = predictions(
        verified(&read(Member::Donor)?, &lock.donor)?,
        &inputs,
        ["donor"],
    )?;
    let ([base, matched, memory, permuted], target_elapsed) = predictions(
        verified(&read(Member::Target)?, &lock.target)?,
        &inputs,
        TARGET,
    )?;

    // Open the truth only after all decision traces pass the original frozen lock.
    let truth: Vec<Gold> = serde_json::from_value(verified(&read(Member::Labels)?, &pins.labels)?)?;
    if truth.len() != ROWS
        || truth
            .iter()
            .zip(&inputs)
            .any(|(gold, row)| gold.hash != row.hash || gold.label >= 4)
    {
        return Err(invalid("test labels differ from the frozen question order"));
    }
    let gold: Choices = std::array::from_fn(|i| truth[i].label);
    let scores = ["donor", "base", "matched", "memory", "permuted"]
        .into_iter()
        .zip([&donor, &base, &matched, &memory, &permuted])
        .map(|(mode, choices)| (mode, accuracy(&gold, choices)))
        .collect();
    let comparisons = CONTROLS
        .into_iter()
        .zip(paired(&gold, [&base, &permuted, &matched], &memory))
        .collect::<BTreeMap<_, _>>();
    let mut recovery = Recovery {
        recovered: 0,
        possible: 0,
    };
    for i in 0..ROWS {
        if donor[i] == gold[i] && base[i] != gold[i] {
            recovery.possible += 1;
            recovery.recovered += usize::from(memory[i] == gold[i]);
        }
    }
    let pilot_advantage = comparisons.values().all(|value| value.paired_95[0] > 0.0);
    Ok(Report {
        n: ROWS,
        pilot_only: true,
        known_pretraining_overlap: "UNKNOWN",
        scores,
        comparisons,
        recovery,
        elapsed_joint_only: BTreeMap::from([("donor", donor_elapsed), ("target", target_elapsed)]),
        pilot_advantage,
        physical_distributed_not_verified_here: true,
    })
}

fn predictions<const N: usize>(
    trace: Value,
    rows: &[Question],
    modes: [&str; N],
) -> io::Result<([Choices; N], Elapsed)> {
    let trace = trace
        .as_object()
        .filter(|trace| trace.len() == rows.len())
        .ok_or_else(|| invalid("prediction trace does not cover the frozen cohort"))?;
    let mut choices = [[0; ROWS]; N];
    let mut elapsed = [0; ROWS];
    for (i, row) in rows.iter().enumerate() {
        let entry = trace
            .get(&row.hash)
            .ok_or_else(|| invalid("frozen question prediction is missing"))?;
        let logits = entry["logits"]
            .as_object()
            .filter(|all| all.len() == N)
            .ok_or_else(|| invalid("prediction modes are incomplete"))?;
        for (j, mode) in modes.into_iter().enumerate() {
            let raw = logits
                .get(mode)
                .ok_or_else(|| invalid("expected prediction mode is missing"))?;
            choices[j][i] = decision(serde_json::from_value(raw.clone())?)?;
        }
        elapsed[i] = entry["joint_us"]
            .as_u64()
            .filter(|us| *us > 0)
            .ok_or_else(|| invalid("joint latency must be a positive integer"))?;
    }
    elapsed.sort_unstable();
    Ok((
        choices,
        Elapsed {
            n: ROWS,
            p50_us: elapsed[ROWS.div_ceil(2) - 1],
            p95_us: elapsed[(ROWS * 95).div_ceil(100) - 1],
        },
    ))
}

fn decision(logits: [f64; 4]) -> io::Result<u8> {
    if !logits.iter().all(|value| value.is_finite()) {
        return Err(invalid("non-finite pilot logits"));
    }
    let mut best = 0;
    for i in 1..logits.len() {
        if logits[i] > logits[best] {
            best = i;
        }
    }
    Ok(best as u8)
}

fn accuracy(gold: &Choices, guesses: &Choices) -> Accuracy {
    let mut confusion = [[0; 4]; 4];
    let mut correct = 0;
    for (&label, &guess) in gold.iter().zip(guesses) {
        confusion[usize::from(label)][usize::from(guess)] += 1;
        correct += usize::from(label == guess);
    }
    Accuracy {
        correct,
        accuracy: correct as f64 / ROWS as f64,
        confusion,
    }
}

// Match NumPy PCG64 for the registered seed 39017 and bounds [0,128).
// Each raw word supplies the low and then the high uint32; multiplying
// by the power-of-two range retains the seven high bits of each half.
struct PairedSample(u128);

impl PairedSample {
    fn new() -> Self {
        Self(259_518_636_700_048_331_169_698_990_391_114_783_713)
    }

    fn indices(&mut self) -> [usize; 2] {
        self.0 = self
            .0
            .wrapping_mul(47_026_247_687_942_121_848_144_207_491_837_523_525)
            .wrapping_add(278_235_044_735_271_666_640_539_660_463_116_319_211);
        let mixed = (self.0 as u64 ^ (self.0 >> 64) as u64).rotate_right((self.0 >> 122) as u32);
        [((mixed >> 25) & 127) as usize, (mixed >> 57) as usize]
    }
}

fn percentile(sorted: &[i16], q: f64) -> f64 {
    let rank = (sorted.len() - 1) as f64 * q;
    let low = rank as usize;
    let weight = rank - low as f64;
    let left = f64::from(sorted[low]) / ROWS as f64;
    let right = f64::from(sorted[rank.ceil() as usize]) / ROWS as f64;
    if weight < 0.5 {
        left + (right - left) * weight
    } else {
        right - (right - left) * (1.0 - weight)
    }
}

fn paired(gold: &Choices, controls: [&Choices; 3], memory: &Choices) -> [Comparison; 3] {
    let deltas = controls.map(|control| {
        let mut delta = [0i16; ROWS];
        for (i, label) in gold.iter().enumerate() {
            delta[i] = i16::from(memory[i] == *label) - i16::from(control[i] == *label);
        }
        delta
    });
    let mut values = deltas.map(|_| Vec::with_capacity(RESAMPLES));
    let mut random = PairedSample::new();
    for _ in 0..RESAMPLES {
        let mut sums = [0i16; 3];
        for _ in 0..ROWS / 2 {
            let [a, b] = random.indices();
            for (sum, delta) in sums.iter_mut().zip(&deltas) {
                *sum += delta[a] + delta[b];
            }
        }
        for (values, sum) in values.iter_mut().zip(sums) {
            values.push(sum);
        }
    }
    std::array::from_fn(|i| {
        let samples = &mut values[i];
        samples.sort_unstable();
        let fixed = deltas[i].iter().filter(|&&delta| delta == 1).count();
        let lost = deltas[i].iter().filter(|&&delta| delta == -1).count();
        let net = fixed as i32 - lost as i32;
        Comparison {
            fixed,
            lost,
            net,
            accuracy_delta: f64::from(net) / ROWS as f64,
            paired_95: [percentile(samples, 0.025), percentile(samples, 0.975)],
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hex;

    #[test]
    fn bootstrap_indices_match_the_complete_frozen_numpy_draw() {
        let mut sample = PairedSample::new();
        let indices = (0..RESAMPLES * ROWS / 2)
            .flat_map(|_| sample.indices().map(|i| i as u8))
            .collect::<Vec<_>>();
        assert_eq!(
            hex(&hash(&indices)),
            "518b5c8d03584867e100aa0202bc6539f08817734e5aa46a0be53895a1a3aea3"
        );
    }

    #[test]
    fn scoring_keeps_first_tie_and_rejects_duplicate_members() -> io::Result<()> {
        assert_eq!(decision([1.0, 3.0, 3.0, 2.0])?, 1);
        assert!(decision([f64::INFINITY, 0.0, 1.0, 2.0]).is_err());
        let raw = br#"{"trace":{"extra":0,"extra":0}}"#;
        assert!(verified(raw, &hex(&hash(raw))).is_err());
        let gold = [0; ROWS];
        let wrong = [1; ROWS];
        let observed = paired(&gold, [&wrong, &gold, &wrong], &gold);
        assert_eq!(observed[0].paired_95, [1.0, 1.0]);
        assert_eq!(observed[1].paired_95, [0.0, 0.0]);
        assert_eq!(observed[2].fixed, ROWS);
        Ok(())
    }
}
