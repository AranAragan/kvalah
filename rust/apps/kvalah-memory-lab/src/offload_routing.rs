//! Offline review of observed MCP routing levels and counting-stub requests.
use crate::{hash, hex, parse_id, pilot_score::parse_unique_json};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, io};

const CASES: [(&str, u8, u64); 20] = [
    ("paths-only", 2, 1),
    ("mixed", 2, 1),
    ("already", 3, 0),
    ("part", 2, 1),
    ("part-too-short", 3, 0),
    ("known-context", 3, 0),
    ("no-input", 3, 0),
    ("denied", 0, 0),
    ("sensitive", 0, 0),
    ("limit", 0, 0),
    ("missing", 0, 0),
    ("offline", 3, 1),
    ("busy", 3, 1),
    ("prefer", 1, 0),
    ("exact", 1, 1),
    ("conflict", 3, 1),
    ("scope", 0, 0),
    ("inline", 2, 1),
    ("loaded-inline", 3, 0),
    ("explicit-draft", 2, 1),
];

#[derive(Deserialize)]
struct Receipt {
    source: String,
    exe: String,
    kind: String,
    results: BTreeMap<String, Observation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Observation {
    level: Value,
    bridge_calls: u64,
    local_tokens_observed: Option<TokenObservation>,
}

#[derive(Deserialize)]
struct TokenObservation {
    reported: bool,
    calls: Option<u64>,
}

#[derive(Serialize)]
pub struct Review {
    source: String,
    binary_sha256: String,
    receipt_sha256: String,
    scope: &'static str,
    cases_observed: usize,
    token_fields_captured: usize,
    token_counts_explicit: usize,
    pub passed: bool,
    reasons: Vec<String>,
}

pub fn review(raw: &[u8], commit: &str, binary: &str, require_capture: bool) -> io::Result<Review> {
    let receipt: Receipt = serde_json::from_value(parse_unique_json(raw)?)?;
    if commit.len() != 40
        || !commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        || receipt.source != commit
        || parse_id(binary).is_err()
        || receipt.exe != binary
        || receipt.kind != "MCP to counting HTTP stub"
    {
        return Err(io::Error::other(
            "Offload routing fixture scope or binary differs",
        ));
    }
    let mut reasons = Vec::new();
    if receipt.results.len() != CASES.len() {
        reasons.push("unexpected routing fixture roster".into());
    }
    for (name, level, requests) in CASES {
        let Some(actual) = receipt.results.get(name) else {
            reasons.push(format!("{name}: observation missing"));
            continue;
        };
        let correct_level = if level == 0 {
            actual.level == "error"
        } else {
            actual.level == u64::from(level)
        };
        if !correct_level || actual.bridge_calls != requests {
            reasons.push(format!("{name}: routing level or request count differs"));
        }
        match &actual.local_tokens_observed {
            None if require_capture => {
                reasons.push(format!("{name}: token field was not captured"))
            }
            Some(tokens) if tokens.reported != tokens.calls.is_some() => {
                reasons.push(format!("{name}: invalid token count observation"))
            }
            Some(tokens) if matches!(level, 1 | 3) && tokens.calls.is_some_and(|n| n != 0) => {
                reasons.push(format!("{name}: unexpected local model call"))
            }
            _ => {}
        }
    }
    let tokens = || {
        receipt
            .results
            .values()
            .filter_map(|case| case.local_tokens_observed.as_ref())
    };
    Ok(Review {
        source: receipt.source,
        binary_sha256: receipt.exe,
        receipt_sha256: hex(&hash(raw)),
        scope: "counting loopback HTTP stub",
        cases_observed: receipt.results.len(),
        token_fields_captured: tokens().count(),
        token_counts_explicit: tokens().filter(|observed| observed.calls.is_some()).count(),
        passed: reasons.is_empty(),
        reasons,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, json};

    #[test]
    fn recomputes_routes_and_preserves_missing_token_observations() {
        let commit = "a".repeat(40);
        let bin = "b".repeat(64);
        let cases: Map<_, _> = CASES.into_iter().map(|(name, level, calls)| {
            let level = if level == 0 { json!("error") } else { json!(level) };
            (name.into(), json!({"level":level,"bridgeCalls":calls,"localTokensObserved":{"reported":true,"calls":0},"ok":true}))
        }).collect();
        let mut receipt = json!({
            "source":commit,"exe":bin,"kind":"MCP to counting HTTP stub",
            "results":cases,"failures":[]
        });
        let review_fixture = |receipt: &Value, require_capture| {
            review(
                &serde_json::to_vec(receipt).unwrap(),
                &commit,
                &bin,
                require_capture,
            )
            .unwrap()
        };
        assert!(review_fixture(&receipt, true).passed);
        assert!(
            review(
                &serde_json::to_vec(&receipt).unwrap(),
                &commit,
                &"c".repeat(64),
                true
            )
            .is_err()
        );
        receipt["results"]["prefer"]["localTokensObserved"]["calls"] = json!(1);
        receipt["results"]["exact"]["bridgeCalls"] = json!(0);
        assert_eq!(review_fixture(&receipt, true).reasons.len(), 2);
        receipt["results"]["prefer"]
            .as_object_mut()
            .unwrap()
            .remove("localTokensObserved");
        receipt["results"]["exact"]["bridgeCalls"] = json!(1);
        assert!(review_fixture(&receipt, false).passed);
        assert!(!review_fixture(&receipt, true).passed);
        receipt["results"]["prefer"]["localTokensObserved"] = json!({"reported":true,"calls":null});
        assert!(!review_fixture(&receipt, true).passed);
        receipt["results"]["prefer"]["localTokensObserved"] =
            json!({"reported":false,"calls":null});
        let captured = review_fixture(&receipt, true);
        assert!(captured.passed);
        assert_eq!(captured.token_fields_captured, 20);
        assert_eq!(captured.token_counts_explicit, 19);
        receipt["results"].as_object_mut().unwrap().remove("scope");
        assert!(
            review_fixture(&receipt, false)
                .reasons
                .iter()
                .any(|reason| reason.contains("scope"))
        );
    }
}
