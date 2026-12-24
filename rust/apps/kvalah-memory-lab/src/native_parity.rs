//! Native acceptance of the frozen 91-case workspace replay. The independently
//! checked historical oracle still supplies the replay witness.
use crate::{hash, hex, pilot_score::parse_unique_json};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    io::Read,
    path::Path,
};

const CASES: u64 = 91;
const BASE_TESTS: u64 = 16;
const CASES_SHA256: &str = "e46e26ba53eb3b054fda2b013ece26225e6b13ce668602bcff457293c1f5b8d4";
const GOLDEN_SHA256: &str = "2169a13f135b203f6c379845c04457b7e744afae9bd84a0aefb5a7b35d12f7f1";
const ORACLE: &str = "6bf57cad12c1d6c706d7967d25963472eb0afad6";
const ORACLE_TREE: &str = "ce65870b3d735241bd2ef9b6e5e643fa17ec0221";

#[derive(Debug, Serialize)]
struct Profile {
    exact: u64,
    valid: bool,
}

#[derive(Debug, Serialize)]
struct Profiles {
    debug: Profile,
    release: Profile,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub status: &'static str,
    rust_tests_passed: u64,
    profiles: Profiles,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn read(dir: &Path, member: &str) -> io::Result<Vec<u8>> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    let path = dir.join(member);
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(invalid("Native parity member must be a regular file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(invalid("Native parity member exceeds its limit"));
    }
    Ok(bytes)
}

fn total(fields: &mut std::str::Split<'_, &str>, label: &str) -> io::Result<u64> {
    fields
        .next()
        .and_then(|field| field.strip_suffix(label))
        .and_then(|number| number.parse().ok())
        .ok_or_else(|| invalid("invalid Cargo test count"))
}

#[derive(Default)]
struct CargoSuite {
    announced: Option<u64>,
    child_counts: BTreeSet<u64>,
    terminal: Option<(u64, bool)>,
}

impl CargoSuite {
    fn terminal(&mut self, result: &str) -> io::Result<()> {
        let (status, counts) = result
            .split_once(". ")
            .ok_or_else(|| invalid("invalid Cargo test terminal result"))?;
        let mut fields = counts.split("; ");
        let passed = total(&mut fields, " passed")?;
        let failed = total(&mut fields, " failed")?;
        let ignored = total(&mut fields, " ignored")?;
        let measured = total(&mut fields, " measured")?;
        total(&mut fields, " filtered out")?;
        let counted = passed
            .checked_add(failed)
            .and_then(|sum| sum.checked_add(ignored))
            .and_then(|sum| sum.checked_add(measured));
        if fields
            .next()
            .is_none_or(|field| !field.starts_with("finished in "))
            || !matches!(status, "ok" | "FAILED")
            || counted.is_none()
        {
            return Err(invalid("invalid Cargo test terminal result"));
        }
        self.terminal = (counted == self.announced
            && counted.is_some_and(|count| !self.child_counts.contains(&count)))
        .then_some((passed, status == "ok" && failed == 0 && ignored == 0));
        Ok(())
    }

    fn fold(self, totals: &mut (u64, bool)) -> io::Result<()> {
        let (passed, clean) = self
            .terminal
            .ok_or_else(|| invalid("Cargo test suite is missing a matching terminal result"))?;
        totals.0 = totals
            .0
            .checked_add(passed)
            .ok_or_else(|| invalid("Cargo test totals overflowed"))?;
        totals.1 &= clean;
        Ok(())
    }
}

fn cargo_tests(bytes: &[u8]) -> io::Result<(u64, bool)> {
    let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
    let mut current = None::<CargoSuite>;
    let mut totals = (0, true);
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("Running ") || trimmed.starts_with("Doc-tests ") {
            if let Some(previous) = current.replace(CargoSuite::default()) {
                previous.fold(&mut totals)?;
            }
        } else if let Some(suite) = &mut current {
            // Some crash tests launch another libtest process on this stream.
            // Cargo's banner starts the outer suite. The first count and last
            // terminal within that section describe the outer suite.
            if let Some(rest) = line.strip_prefix("running ")
                && let Some(count) = rest
                    .strip_suffix(" tests")
                    .or_else(|| rest.strip_suffix(" test"))
            {
                let count = count.parse().map_err(io::Error::other)?;
                if suite.announced.is_none() {
                    suite.announced = Some(count);
                } else {
                    suite.child_counts.insert(count);
                }
                suite.terminal = None;
            } else if let Some(result) = line.strip_prefix("test result: ") {
                suite.terminal(result)?;
            }
        }
    }
    current
        .ok_or_else(|| invalid("Cargo test records are missing"))?
        .fold(&mut totals)?;
    Ok(totals)
}

fn observations(array: &Value) -> io::Result<BTreeMap<&str, &Value>> {
    let rows = array
        .as_array()
        .ok_or_else(|| invalid("Native parity observations are missing"))?;
    let mut by_id = BTreeMap::new();
    for row in rows {
        let id = row["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| invalid("Native parity observation ID is missing"))?;
        let outcome = row
            .get("outcome")
            .filter(|outcome| outcome.is_object())
            .ok_or_else(|| invalid("Native parity outcome is missing"))?;
        if by_id.insert(id, outcome).is_some() {
            return Err(invalid("duplicate Native parity observation"));
        }
    }
    Ok(by_id)
}

// The current gate requires all cases to be exactly equal. JSON numbers are
// compared as the replay oracle sees them, including the sign of zero.
fn exact_value(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) => {
            a.as_f64().map(f64::to_bits) == b.as_f64().map(f64::to_bits)
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| exact_value(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| exact_value(a, b)))
        }
        _ => actual == expected,
    }
}

fn profile(
    dir: &Path,
    name: &str,
    cases: &[Value],
    expected: &BTreeMap<&str, &Value>,
) -> io::Result<Profile> {
    let actual = parse_unique_json(&read(dir, &format!("{name}-observations.json"))?)?;
    let actual = observations(&actual)?;
    let witness = parse_unique_json(&read(dir, &format!("{name}-parity.json"))?)?;
    let exact = actual
        .iter()
        .filter(|(id, value)| {
            expected
                .get(*id)
                .is_some_and(|expected| exact_value(value, expected))
        })
        .count() as u64;
    let roster_matches = witness["results"].as_array().is_some_and(|rows| {
        rows.len() == cases.len()
            && rows.iter().zip(cases).all(|(row, case)| {
                row["id"] == case["id"]
                    && row["operation"] == case["op"]
                    && row["comparator"] == case["compare"]
                    && row["classification"] == "EXACT_MATCH"
            })
    });
    let valid = exact == CASES
        && actual.len() as u64 == CASES
        && witness["status"] == "PASS"
        && witness["mode"] == "replay"
        && witness["oracle_commit"] == ORACLE
        && witness["oracle_tree"] == ORACLE_TREE
        && witness["golden_fixture_sha256"] == CASES_SHA256
        && witness["oracle_matches_golden"] == true
        && witness["case_count"] == CASES
        && witness["counts"].as_object().is_some_and(|counts| {
            counts.len() == 1 && counts.get("EXACT_MATCH").and_then(Value::as_u64) == Some(CASES)
        })
        && roster_matches;
    Ok(Profile { exact, valid })
}

pub fn review(dir: &Path, fixture_dir: &Path) -> io::Result<Report> {
    let cases = read(fixture_dir, "cases.json")?;
    let golden = read(fixture_dir, "golden.json")?;
    if hex(&hash(&cases)) != CASES_SHA256 || hex(&hash(&golden)) != GOLDEN_SHA256 {
        return Err(invalid(
            "Native parity fixture bytes differ from the frozen files",
        ));
    }
    let cases: Vec<Value> = serde_json::from_slice(&cases)?;
    let golden = parse_unique_json(&golden)?;
    let expected = observations(&golden["observations"])?;
    if cases.len() as u64 != CASES || expected.len() != cases.len() {
        return Err(invalid("Native parity frozen roster is incomplete"));
    }
    let (passed, clean) = cargo_tests(&read(dir, "rust-tests.log")?)?;
    let (original, original_clean) = cargo_tests(&read(dir, "original-tests.log")?)?;
    let profiles = Profiles {
        debug: profile(dir, "debug", &cases, &expected)?,
        release: profile(dir, "release", &cases, &expected)?,
    };
    let ok = original == BASE_TESTS
        && passed > original
        && clean
        && original_clean
        && profiles.debug.valid
        && profiles.release.valid;
    Ok(Report {
        status: if ok { "PASS" } else { "FAIL" },
        rust_tests_passed: passed,
        profiles,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_terminal_requires_all_announced_tests_and_no_ignored_cases() {
        let report = "     Running unittests src/main.rs (suite)\nrunning 2 tests\nrunning 1 test\n\
            test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.01s\n";
        assert_eq!(cargo_tests(report.as_bytes()).unwrap(), (2, true));
        assert!(
            cargo_tests(b"     Running tests/faults.rs (suite)\nrunning 2 tests\nrunning 1 test\n")
                .is_err()
        );
        assert!(cargo_tests(report.replace("2 passed", "1 passed").as_bytes()).is_err());
        let ignored = report.replace(
            "2 passed; 0 failed; 0 ignored",
            "1 passed; 0 failed; 1 ignored",
        );
        assert_eq!(cargo_tests(ignored.as_bytes()).unwrap(), (1, false));
        let ambiguous = report.replace("running 1 test", "running 2 tests");
        assert!(cargo_tests(ambiguous.as_bytes()).is_err());
        let failed = ignored.replace(
            "ok. 1 passed; 0 failed; 1 ignored",
            "FAILED. 1 passed; 1 failed; 0 ignored",
        );
        assert_eq!(cargo_tests(failed.as_bytes()).unwrap(), (1, false));
    }

    #[test]
    fn exact_numbers_match_the_oracle_and_conflicting_ids_are_invalid() {
        let parse = |text: &str| parse_unique_json(text.as_bytes()).unwrap();
        assert!(exact_value(
            &parse(r#"{"a":[1,2]}"#),
            &parse(r#"{"a":[1.0,2.0]}"#)
        ));
        assert!(!exact_value(
            &parse(r#"{"a":-0.0}"#),
            &parse(r#"{"a":0.0}"#)
        ));
        assert!(
            observations(&parse(
                r#"[{"id":"a","outcome":{}},{"id":"a","outcome":{}}]"#
            ))
            .is_err()
        );
    }
}
