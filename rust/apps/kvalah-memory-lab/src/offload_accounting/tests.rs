use super::*;
use serde_json::json;
use std::io::Cursor;

fn receipt(arm: &str) -> Value {
    let variant = arm == "variant";
    let parts = json!({
        "source": if variant { 0 } else { 35 },
        "arguments": if variant { 6 } else { 0 },
        "response": if variant { 7 } else { 0 },
        "schema": 3, "retry": 2, "verification": 1, "other": 4,
    });
    json!({
        "pair": "toy1", "arm": arm, "kind": "synthetic",
        "snapshot": "a".repeat(64), "task": "b".repeat(64), "configuration": "c".repeat(64),
        "order": "BA", "quality": "correct", "wallMs": 60,
        "local": {"calls": 0, "input": 0, "output": 0},
        "turns": [{
            "receipt": if variant { "1".repeat(64) } else { "0".repeat(64) },
            "breakdown": parts, "input": if variant { 23 } else { 45 },
            "cached": 5, "output": 10,
        }],
    })
}

#[test]
fn paired_counters_follow_the_legacy_partition_and_reject_substitution() -> io::Result<()> {
    let a = receipt("baseline");
    let b = receipt("variant");
    let report = serde_json::to_value(measure(&[a.clone(), b.clone()])?)?;
    assert_eq!(report["status"], "SYNTHETIC");
    let delta = &report["results"][0]["baselineMinusVariant"];
    assert_eq!(delta["input"], 22);
    assert_eq!(delta["uncached"], 22);
    assert_eq!(delta["output"], 0);
    assert_eq!(
        serde_json::to_value(measure(&[])?)?,
        json!({"status":"NOT_MEASURED","pairs":0})
    );
    assert!(measure(std::slice::from_ref(&a)).is_err());
    assert!(measure(&[a.clone(), b.clone(), b.clone()]).is_err());
    for (key, replacement) in [
        ("snapshot", json!("d".repeat(64))),
        ("kind", json!("usage")),
        ("order", json!("AB")),
    ] {
        let mut other = b.clone();
        other[key] = replacement;
        assert!(measure(&[a.clone(), other]).is_err());
    }
    for (key, replacement) in [
        ("cached", json!(24)),
        ("input", json!(3)),
        ("output", json!(-1)),
        ("receipt", json!("0".repeat(64))),
        ("output", json!(true)),
        ("output", json!(1.0)),
        ("output", json!(1u64 << 53)),
    ] {
        let mut other = b.clone();
        other["turns"][0][key] = replacement;
        assert!(measure(&[a.clone(), other]).is_err());
    }
    assert!(
        read_rows(
            Cursor::new(br#"{"ignored":{"duplicate":0,"duplicate":1}}"#),
            true
        )
        .is_err()
    );
    Ok(())
}

fn study_rows() -> Vec<Value> {
    ARMS.chars()
        .enumerate()
        .map(|(index, arm)| {
            let mut row = receipt(if index == 0 { "baseline" } else { "variant" });
            row["turns"][0]["receipt"] = json!(index.to_string().repeat(64));
            row["local"]["calls"] = json!(u64::from(arm == 'D'));
            row["arm"] = json!(arm);
            row["order"] = json!("CABDE");
            for (key, value) in VOLUME.into_iter().zip([8, 0, 0, 1, 4, 3]) {
                row[key] = json!(value);
            }
            row
        })
        .collect()
}

#[test]
fn study_reports_envelope_once_and_preserves_counterbalanced_order() -> io::Result<()> {
    let rows = study_rows();
    let report = serde_json::to_value(study(&rows)?)?;
    assert_eq!(report["status"], "CLOUD_TOKEN_SAVINGS_NOT_MEASURED");
    assert_eq!(report["avoidedLocalCallsVsD"]["C"], 1);
    assert_eq!(report["comparisonsWithA"]["C"]["results"][0]["order"], "BA");
    assert_eq!(report["traffic"]["C"]["wireBytes"], 8);
    for (key, replacement) in [
        ("turns", rows[2]["turns"].clone()),
        ("wireBytes", json!(4)),
        ("order", json!("EABCD")),
        ("kind", json!("usage")),
        ("task", json!("d".repeat(64))),
        ("arm", json!("X")),
    ] {
        let mut changed = rows.clone();
        changed[4][key] = replacement;
        assert!(study(&changed).is_err());
    }
    assert!(study(&rows[..4]).is_err());
    Ok(())
}

#[test]
fn frozen_plan_checks_trial_order_answer_and_reported_origin() -> io::Result<()> {
    let configuration = digest_text("test");
    let expected = plan(&configuration)?;
    let mut neighbors = BTreeMap::<_, usize>::new();
    let mut positions = BTreeMap::<_, usize>::new();
    for line in &expected.trials {
        let ordered = line.order.as_bytes();
        assert_eq!(line.snapshot, digest_text(&line.text));
        for pair in ordered.windows(2) {
            *neighbors.entry((pair[0], pair[1])).or_default() += 1;
        }
        for (index, &arm) in ordered.iter().enumerate() {
            *positions.entry((index, arm)).or_default() += 1;
        }
    }
    assert_eq!(
        expected
            .trials
            .iter()
            .map(|row| &row.task)
            .collect::<BTreeSet<_>>()
            .len(),
        10
    );
    assert_eq!(neighbors.len(), 20);
    assert_eq!(positions.len(), 25);
    assert!(
        neighbors
            .values()
            .chain(positions.values())
            .all(|&count| count == 2)
    );
    assert!(review(&configuration, &[]).is_err());

    let mut rows = Vec::new();
    let digest = |n| digest_text(&format!("test fixture receipt {n}"));
    for (index, trial) in expected.trials.iter().enumerate() {
        for (offset, arm) in trial.order.chars().enumerate() {
            let mut row = receipt(if arm == 'A' { "baseline" } else { "variant" });
            row["turns"][0]["receipt"] = json!(digest(index * 5 + offset));
            row["answerSha"] = json!(digest_text(&trial.expected));
            row["arm"] = json!(arm);
            row["pair"] = json!(trial.pair);
            row["order"] = json!(trial.order);
            row["snapshot"] = json!(trial.snapshot);
            row["task"] = json!(trial.task);
            row["configuration"] = json!(trial.configuration);
            for (field, value) in VOLUME.into_iter().zip([8, 0, 0, 1, 4, 3]) {
                row[field] = json!(value);
            }
            rows.push(row);
        }
    }
    assert!(review(&configuration, &rows).is_err());
    for row in &mut rows {
        row["kind"] = json!("usage");
    }
    let validated = review(&configuration, &rows)?;
    assert_eq!(validated.cohorts, 10);
    assert_eq!(validated.status, "REPORTED_USAGE");
    rows[0]["answerSha"] = json!(digest_text("wrong"));
    assert!(
        review(&configuration, &rows)
            .err()
            .is_some_and(|error| error.to_string().contains("wrong answer"))
    );
    Ok(())
}
