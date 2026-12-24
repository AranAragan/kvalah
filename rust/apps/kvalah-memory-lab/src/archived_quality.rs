//! Replay the registered MT01.3 quality controls from archived scores and routes.
use crate::{LEN, campaign, hash, hex, pilot_score::parse_unique_json};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io};

pub const TARGET: &str = "8cc93096b735177e6226dc308bd52623e30cef194ea739e52e855f3f257375e5";

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArchivePins {
    labels_sha256: String,
    exactlocal: TrialPins,
    exactresume: TrialPins,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QualityAnchor {
    pub qualification: crate::short_campaign::CudaReceiptAnchor,
    pub archive: ArchivePins,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct TrialPins {
    predictions_sha256: String,
    route_sha256: String,
}

#[derive(Serialize)]
pub struct ArchivedControls {
    questions: usize,
    score_correct: BTreeMap<&'static str, usize>,
    leave_one_out_same_choice: usize,
    cross_half_same_choice: [usize; 2],
    archived_trials: BTreeMap<&'static str, Trial>,
}

#[derive(Serialize)]
struct Trial {
    score_values_exact: usize,
    pages_exact: usize,
    predictions_sha256: String,
    route_sha256: String,
}

#[derive(Deserialize)]
struct Label {
    hash: String,
    label: usize,
}

struct Row {
    scores: [[f64; 4]; 4],
    label: usize,
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn pin(raw: &[u8], expected: &str, name: &str) -> io::Result<()> {
    if hex(&hash(raw)) != expected {
        return Err(invalid(format!("archived quality digest differs ({name})")));
    }
    Ok(())
}

fn choice(row: &[f64; 4]) -> usize {
    row.iter()
        .enumerate()
        .reduce(|best, next| if next.1 > best.1 { next } else { best })
        .expect("each score row contains four choices")
        .0
}

fn bias_controls(rows: &[Row]) -> (usize, [usize; 2]) {
    let centered: Vec<[f64; 4]> = rows
        .iter()
        .map(|row| {
            let shift: [f64; 4] = std::array::from_fn(|i| row.scores[1][i] - row.scores[0][i]);
            let mean = shift.iter().sum::<f64>() / 4.0;
            shift.map(|value| value - mean)
        })
        .collect();
    let agrees = |index: usize, examples: &[usize]| {
        let adjusted = std::array::from_fn(|i| {
            let correction =
                examples.iter().map(|&row| centered[row][i]).sum::<f64>() / examples.len() as f64;
            rows[index].scores[0][i] + correction
        });
        choice(&adjusted) == choice(&rows[index].scores[1])
    };
    let loo = (0..rows.len())
        .filter(|&held_out| {
            let examples = (0..rows.len())
                .filter(|&i| i != held_out)
                .collect::<Vec<_>>();
            agrees(held_out, &examples)
        })
        .count();
    let halves: [Vec<usize>; 2] = [(0..64).collect(), (64..128).collect()];
    let cross = [0, 1].map(|train| {
        halves[1 - train]
            .iter()
            .filter(|&&test| agrees(test, &halves[train]))
            .count()
    });
    (loo, cross)
}

fn replay_trial(
    predictions: &[u8],
    route: &[u8],
    pins: &TrialPins,
    pages: &[campaign::PageIdentity],
    rows: &[Row],
    name: &str,
) -> io::Result<Trial> {
    pin(predictions, &pins.predictions_sha256, name)?;
    pin(route, &pins.route_sha256, name)?;
    let scores = parse_unique_json(predictions)?;
    let mut route = std::str::from_utf8(route)
        .map_err(io::Error::other)?
        .lines();
    let header = parse_unique_json(
        route
            .next()
            .ok_or_else(|| invalid("archived route header missing"))?
            .as_bytes(),
    )?;
    if header["mode"] != "score-local"
        || !header["sources"].as_array().is_some_and(Vec::is_empty)
        || scores
            .as_object()
            .is_none_or(|rows| rows.len() != pages.len())
    {
        return Err(invalid(
            "archived trial mode, sources or question set differs",
        ));
    }
    for (page, row) in pages.iter().zip(rows) {
        let prediction = &scores[&page.row];
        let saved: [f64; 4] = serde_json::from_value(prediction["logits"]["score-local"].clone())?;
        let route = route
            .next()
            .ok_or_else(|| invalid("archived page route missing"))?;
        let traced = parse_unique_json(route.as_bytes())?;
        if prediction["hits"] != page.positions
            || saved != row.scores[1]
            || traced["i"] != page.source_index
            || traced["bytes"] != page.positions * LEN
            || traced["row_digest"] != page.sha256
            || !traced["remote"]
                .as_object()
                .is_some_and(|sources| sources.len() == 1 && sources.contains_key("msi"))
        {
            return Err(invalid(
                "archived logits, page identity or local provenance differs",
            ));
        }
    }
    if route.next().is_some() {
        return Err(invalid("archived trial contains extra page routes"));
    }
    Ok(Trial {
        score_values_exact: rows.len() * 4,
        pages_exact: pages.len(),
        predictions_sha256: pins.predictions_sha256.clone(),
        route_sha256: pins.route_sha256.clone(),
    })
}

/// Read only original archived members with independently retained digests.
/// The current candidate's short signed receipt is verified separately.
pub fn verify(
    pins: &ArchivePins,
    catalog: &[u8],
    mut read: impl FnMut(&'static str) -> io::Result<Vec<u8>>,
) -> io::Result<ArchivedControls> {
    let pages = campaign::catalog(catalog)?;
    let original = read("quality-target.json")?;
    let labels = read("quality-labels.json")?;
    pin(&original, TARGET, "target")?;
    pin(&labels, &pins.labels_sha256, "labels")?;
    let target = parse_unique_json(&original)?;
    let labels: Vec<Label> = serde_json::from_value(parse_unique_json(&labels)?)?;
    let mut gold = BTreeMap::new();
    for label in labels {
        if label.label >= 4 || gold.insert(label.hash, label.label).is_some() {
            return Err(invalid(
                "archived labels contain an invalid or repeated choice",
            ));
        }
    }
    if gold.len() != pages.len()
        || target
            .as_object()
            .is_none_or(|rows| rows.len() != pages.len())
    {
        return Err(invalid(
            "archived target or label coverage differs from the frozen catalog",
        ));
    }
    let control = ["base", "memory", "matched", "permuted"];
    let rows = pages
        .iter()
        .map(|page| -> io::Result<Row> {
            let saved = &target[&page.row];
            let label = gold
                .remove(&page.row)
                .ok_or_else(|| invalid("missing archived label"))?;
            let mut scores = [[0.0_f64; 4]; 4];
            for (name, vector) in control.into_iter().zip(scores.iter_mut()) {
                *vector = serde_json::from_value(saved["logits"][name].clone())?;
            }
            if saved["hits"] != page.positions
                || scores.iter().flatten().any(|score| !score.is_finite())
            {
                return Err(invalid(
                    "archived reference scores differ from the frozen row",
                ));
            }
            Ok(Row { scores, label })
        })
        .collect::<io::Result<Vec<_>>>()?;
    let score_correct = control
        .into_iter()
        .enumerate()
        .map(|(i, label)| {
            (
                label,
                rows.iter()
                    .filter(|row| choice(&row.scores[i]) == row.label)
                    .count(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let (leave_one_out_same_choice, cross_half_same_choice) = bias_controls(&rows);
    let archived_trials = [
        (
            "exactlocal",
            "quality-exactlocal-predictions.json",
            "quality-exactlocal-route.ndjson",
            &pins.exactlocal,
        ),
        (
            "exactresume",
            "quality-exactresume-predictions.json",
            "quality-exactresume-route.ndjson",
            &pins.exactresume,
        ),
    ]
    .into_iter()
    .map(|(name, predictions, route, pins)| {
        Ok((
            name,
            replay_trial(
                &read(predictions)?,
                &read(route)?,
                pins,
                &pages,
                &rows,
                name,
            )?,
        ))
    })
    .collect::<io::Result<_>>()?;
    Ok(ArchivedControls {
        questions: rows.len(),
        score_correct,
        leave_one_out_same_choice,
        cross_half_same_choice,
        archived_trials,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::{fs, path::PathBuf};

    #[test]
    #[ignore = "requires the original archived quality sources and independent digests"]
    fn archived_trials_and_bias_controls_replay_without_the_model() -> io::Result<()> {
        let directory = PathBuf::from(
            std::env::var_os("MT013_ARCHIVED_QUALITY")
                .ok_or_else(|| invalid("MT013_ARCHIVED_QUALITY was not set"))?,
        );
        let read = |name| fs::read(directory.join(name));
        let catalog = read("quality-catalog.json")?;
        let mut pins: ArchivePins = serde_json::from_slice(&read("archive-pins.json")?)?;
        let observed = verify(&pins, &catalog, read)?;
        assert_eq!(
            observed.score_correct,
            BTreeMap::from([
                ("base", 88),
                ("memory", 82),
                ("matched", 84),
                ("permuted", 81)
            ]),
        );
        assert_eq!(observed.leave_one_out_same_choice, 128);
        assert_eq!(observed.cross_half_same_choice, [64, 64]);
        assert_eq!(observed.archived_trials.len(), 2);
        for trial in observed.archived_trials.values() {
            assert_eq!((trial.score_values_exact, trial.pages_exact), (512, 128));
        }

        const LOCAL_ROUTE: &str = "quality-exactlocal-route.ndjson";
        let original = read(LOCAL_ROUTE)?;
        let mut records: Vec<Value> = std::str::from_utf8(&original)
            .map_err(io::Error::other)?
            .lines()
            .map(|line| parse_unique_json(line.as_bytes()))
            .collect::<io::Result<_>>()?;
        records[1]["row_digest"] = Value::String("0".repeat(64));
        let mut altered = Vec::new();
        for record in records {
            serde_json::to_writer(&mut altered, &record)?;
            altered.push(b'\n');
        }
        let substituted = |name| {
            if name == LOCAL_ROUTE {
                Ok(altered.clone())
            } else {
                read(name)
            }
        };
        assert!(verify(&pins, &catalog, substituted).is_err());
        pins.exactlocal.route_sha256 = hex(&hash(&altered));
        assert!(verify(&pins, &catalog, substituted).is_err());
        Ok(())
    }
}
