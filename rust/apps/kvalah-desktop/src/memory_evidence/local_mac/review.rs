//! Offline review of isolated Mac steps against the exact candidate and primary records.

pub(crate) mod packaging;

use super::{Subject, hex_id, read_member, rows};
use crate::memory_evidence::string_map;
use kvalah_memory_lab::ci_evidence::collection::roster;
use kvalah_protocol::hash::sha256;
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, ffi::OsString, io, path::Path};

const FORMAT_MEMBERS: &[&str] = &[
    "inspect.log",
    "prepare.stdout",
    "fmt-local.stdout",
    "release.stdout",
    "fmt.log",
    "toolchain.log",
    "msrv-host.log",
];
const TOPOLOGY_MEMBERS: &[&str] = &[
    "inspect.log",
    "prepare.stdout",
    "check.stdout",
    "topology.log",
    "rustc.log",
];
const NATIVE_MEMBERS: &[&str] = &[
    "inspect.log",
    "prepare.stdout",
    "check.stdout",
    "workspace-native.log",
    "workspace-native-rustc.log",
];
const STEP_MEMBER_LIMIT: u64 = 32 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Anchors {
    origin: String,
    subject: Subject,
    hardware: String,
    original_head: String,
    original_tree: String,
    original_diff_sha256: String,
    #[serde(deserialize_with = "string_map")]
    files: BTreeMap<String, String>,
}

fn require(valid: bool, reason: &'static str) -> io::Result<()> {
    if valid {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, reason))
    }
}

fn collect(
    dir: &Directory,
    anchors: &Anchors,
    members: &'static [&'static str],
    member_limit: u64,
) -> io::Result<BTreeMap<&'static str, Vec<u8>>> {
    require(
        anchors.files.len() == members.len(),
        "local Mac anchor roster differs",
    )?;
    members
        .iter()
        .copied()
        .map(|name| {
            let expected = anchors
                .files
                .get(name)
                .ok_or_else(|| io::Error::other(format!("missing independent pin for {name}")))?;
            let bytes = dir
                .read(name, member_limit)
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other(format!("missing local Mac source {name}")))?;
            if !hex_id(expected, 64) || sha256(&bytes).to_string() != *expected {
                return Err(io::Error::other(format!(
                    "local Mac digest differs for {name}"
                )));
            }
            Ok((name, bytes))
        })
        .collect()
}

fn micros(raw: &str) -> Option<u64> {
    let (seconds, fraction) = raw.split_once('.')?;
    if fraction.len() != 6
        || !fraction.bytes().all(|c| c.is_ascii_digit())
        || !seconds.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    seconds
        .parse::<u64>()
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(fraction.parse::<u64>().ok()?)
}

fn native_rustc(raw: &[u8], version: &str) -> io::Result<bool> {
    let text = std::str::from_utf8(raw).map_err(io::Error::other)?;
    let mut lines = text.lines();
    if !lines
        .next()
        .is_some_and(|line| line.starts_with(&format!("rustc {version} (")))
    {
        return Ok(false);
    }
    let fields = lines
        .map(|line| line.split_once(": "))
        .collect::<Option<Vec<_>>>();
    let Some(fields) = fields else {
        return Ok(false);
    };
    let unique: BTreeMap<_, _> = fields.iter().copied().collect();
    Ok(unique.len() == fields.len()
        && unique.get("binary") == Some(&"rustc")
        && unique.get("host") == Some(&"aarch64-apple-darwin")
        && unique.get("release") == Some(&version))
}

fn validate_identity(anchors: &Anchors, before: &BTreeMap<&str, &str>) -> io::Result<()> {
    anchors.subject.validate()?;
    require(
        anchors.origin == "local_mac"
            && !anchors.hardware.is_empty()
            && hex_id(&anchors.original_head, 40)
            && hex_id(&anchors.original_tree, 40)
            && hex_id(&anchors.original_diff_sha256, 64),
        "invalid local Mac observer scope",
    )?;
    require(
        super::qualified_architecture(before)
            && before.get("hardware") == Some(&anchors.hardware.as_str())
            && before.get("original_head") == Some(&anchors.original_head.as_str())
            && before.get("original_tree") == Some(&anchors.original_tree.as_str())
            && before.get("tracked_diff_sha256") == Some(&anchors.original_diff_sha256.as_str()),
        "Mac identity, architecture or original checkout differs",
    )
}

fn checkout(subject: &Subject, fields: &BTreeMap<&str, &str>) -> bool {
    fields.get("commit") == Some(&subject.commit.as_str())
        && fields.get("tree") == Some(&subject.tree.as_str())
}

fn prepared(subject: &Subject, fields: &BTreeMap<&str, &str>) -> bool {
    checkout(subject, fields)
        && fields.get("prepared") == Some(&"1")
        && fields.get("cargo_lock_sha256") == Some(&subject.cargo_lock_sha256.as_str())
}

fn released(anchors: &Anchors, fields: &BTreeMap<&str, &str>) -> bool {
    checkout(&anchors.subject, fields)
        && fields.get("profile_clean") == Some(&"1")
        && fields.get("build_lock_present") == Some(&"0")
        && fields.get("owned_processes") == Some(&"0")
        && fields.get("original_diff_sha256") == Some(&anchors.original_diff_sha256.as_str())
}

fn step_duration_us(result: &BTreeMap<&str, &str>) -> io::Result<u64> {
    let get = |field| result.get(field).and_then(|raw| raw.parse::<u64>().ok());
    get("monotonic_end_us")
        .zip(get("monotonic_start_us"))
        .and_then(|(finish, start)| finish.checked_sub(start))
        .filter(|duration| *duration > 0)
        .ok_or_else(|| io::Error::other("missing or invalid Mac test timing"))
}

fn review_format(anchors: &Anchors, dir: &Directory) -> io::Result<Value> {
    let files = collect(dir, anchors, FORMAT_MEMBERS, STEP_MEMBER_LIMIT)?;
    let before = rows(&files["inspect.log"])?;
    validate_identity(anchors, &before)?;
    let prepared_fields = rows(&files["prepare.stdout"])?;
    let executed = rows(&files["fmt-local.stdout"])?;
    let after = rows(&files["release.stdout"])?;
    require(
        prepared(&anchors.subject, &prepared_fields) && released(anchors, &after),
        "Mac preparation or release has not been confirmed",
    )?;
    let original = anchors.original_diff_sha256.as_str();
    require(
        executed.get("original_diff_sha256") == Some(&original),
        "original Mac checkout changed",
    )?;
    require(
        executed.get("fmt_exit") == Some(&"0")
            && executed.get("fmt_log_sha256") == Some(&anchors.files["fmt.log"].as_str())
            && executed.get("rust_toolchain_sha256")
                == Some(&anchors.files["toolchain.log"].as_str())
            && executed.get("rust_1_89_host_sha256")
                == Some(&anchors.files["msrv-host.log"].as_str())
            && native_rustc(&files["toolchain.log"], "1.100.1")?
            && native_rustc(&files["msrv-host.log"], "1.89.0")?,
        "Mac format step failed or its referenced inputs differ",
    )?;
    let duration = executed
        .get("monotonic_start")
        .zip(executed.get("monotonic_end"))
        .and_then(|(start, end)| micros(end)?.checked_sub(micros(start)?))
        .filter(|duration| *duration > 0)
        .ok_or_else(|| io::Error::other("missing or invalid Mac format timing"))?;
    Ok(json!({
        "contract": "kvalah-local-mac-format-review/1",
        "origin": "local_mac",
        "subject": anchors.subject,
        "hardware": anchors.hardware,
        "local_os": before.get("os"),
        "local_sdk": before.get("sdk"),
        "architecture": "aarch64-apple-darwin",
        "verified_step": "workspace_format",
        "format_toolchain": "1.100.1",
        "observed_msrv_toolchain": "1.89.0",
        "msrv_build_verified": false,
        "format_duration_us": duration,
        "original_diff_sha256": original,
        "release_observed": true,
        "primary_sha256": anchors.files,
        "local_logical_jobs_passed": 0,
        "hosted_credit": 0,
        "full_campaign_permission": false,
    }))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct Counts {
    ci: usize,
    offload_native: usize,
    rust01: usize,
    workspace_cutover: usize,
}

impl Counts {
    fn corresponds_to_roster(&self) -> bool {
        [
            ("ci", self.ci),
            ("offload-native", self.offload_native),
            ("rust01", self.rust01),
            ("workspace-cutover", self.workspace_cutover),
        ]
        .into_iter()
        .all(|(name, count)| {
            count
                == roster()
                    .iter()
                    .filter(|(workflow, _)| {
                        Path::new(workflow)
                            .file_stem()
                            .is_some_and(|part| part == name)
                    })
                    .count()
        })
    }
}

fn review_topology(anchors: &Anchors, dir: &Directory) -> io::Result<Value> {
    let files = collect(dir, anchors, TOPOLOGY_MEMBERS, STEP_MEMBER_LIMIT)?;
    let before = rows(&files["inspect.log"])?;
    validate_identity(anchors, &before)?;
    let prepared_fields = rows(&files["prepare.stdout"])?;
    let result = rows(&files["check.stdout"])?;
    require(
        prepared(&anchors.subject, &prepared_fields)
            && released(anchors, &result)
            && result.get("cargo_lock_sha256") == Some(&anchors.subject.cargo_lock_sha256.as_str()),
        "Mac topology checkout or release differs",
    )?;
    require(
        result.get("architecture") == Some(&"arm64")
            && native_rustc(&files["rustc.log"], "1.89.0")?
            && result.get("topology_exit") == Some(&"0")
            && result.get("topology_log_sha256") == Some(&anchors.files["topology.log"].as_str())
            && result.get("rustc_log_sha256") == Some(&anchors.files["rustc.log"].as_str())
            && result
                .get("executable_sha256")
                .is_some_and(|digest| hex_id(digest, 64)),
        "Mac topology execution or artifact identity differs",
    )?;
    let counts: Counts = serde_json::from_slice(&files["topology.log"])?;
    require(
        counts.corresponds_to_roster(),
        "Mac topology roster differs",
    )?;
    let duration = step_duration_us(&result)?;
    Ok(json!({
        "contract": "kvalah-local-mac-topology-review/1",
        "origin": "local_mac",
        "subject": anchors.subject,
        "hardware": anchors.hardware,
        "local_os": before.get("os"),
        "local_sdk": before.get("sdk"),
        "architecture": "aarch64-apple-darwin",
        "verified_step": "workflow_topology",
        "rustc": "1.89.0",
        "verified_logical_definitions": roster().len(),
        "definitions_by_workflow": counts,
        "run_duration_us": duration,
        "executable_sha256": result.get("executable_sha256"),
        "primary_sha256": anchors.files,
        "release_observed": true,
        "local_logical_jobs_passed": 0,
        "hosted_credit": 0,
        "full_campaign_permission": false,
    }))
}

fn native_test_counts(log: &[u8]) -> io::Result<(usize, usize)> {
    let text = std::str::from_utf8(log).map_err(io::Error::other)?;
    require(
        text.lines().any(|line| {
            line.trim_start()
                .starts_with("Running unittests src/lib.rs (")
                && line.contains("/kvalah_memory_lab-")
        }),
        "native Mac Memory Lab executable is missing",
    )?;
    let mut results = text
        .lines()
        .filter_map(|line| line.strip_prefix("test result: "));
    let result = results
        .next()
        .and_then(|line| line.strip_prefix("ok. "))
        .ok_or_else(|| io::Error::other("native Mac tests did not pass"))?;
    require(results.next().is_none(), "ambiguous Mac test result")?;
    let (passed, ignored) = result
        .split_once(" passed; 0 failed; ")
        .and_then(|(passed, rest)| {
            let (ignored, _) =
                rest.split_once(" ignored; 0 measured; 0 filtered out; finished in ")?;
            Some((
                passed.parse::<usize>().ok()?,
                ignored.parse::<usize>().ok()?,
            ))
        })
        .ok_or_else(|| io::Error::other("native Mac test counts are incomplete"))?;
    let planned = text
        .lines()
        .find_map(|line| line.strip_prefix("running ")?.strip_suffix(" tests"))
        .and_then(|count| count.parse::<usize>().ok());
    require(
        passed > 0 && planned.is_some() && passed.checked_add(ignored) == planned,
        "native Mac test count does not cover its roster",
    )?;
    Ok((passed, ignored))
}

fn review_native(anchors: &Anchors, dir: &Directory) -> io::Result<Value> {
    let files = collect(dir, anchors, NATIVE_MEMBERS, STEP_MEMBER_LIMIT)?;
    let before = rows(&files["inspect.log"])?;
    validate_identity(anchors, &before)?;
    let prepared_fields = rows(&files["prepare.stdout"])?;
    let result = rows(&files["check.stdout"])?;
    require(
        prepared(&anchors.subject, &prepared_fields) && released(anchors, &result),
        "native Mac test checkout or release differs",
    )?;
    require(
        result.get("architecture") == Some(&"arm64")
            && native_rustc(&files["workspace-native-rustc.log"], "1.89.0")?
            && result.get("native_test_exit") == Some(&"0")
            && result.get("native_log_sha256")
                == Some(&anchors.files["workspace-native.log"].as_str())
            && result.get("rustc_log_sha256")
                == Some(&anchors.files["workspace-native-rustc.log"].as_str()),
        "native Mac test execution or artifact identity differs",
    )?;
    let duration = step_duration_us(&result)?;
    let (passed, ignored) = native_test_counts(&files["workspace-native.log"])?;
    Ok(json!({
        "contract": "kvalah-local-mac-native-review/1",
        "origin": "local_mac",
        "subject": anchors.subject,
        "hardware": anchors.hardware,
        "local_os": before.get("os"),
        "local_sdk": before.get("sdk"),
        "architecture": "aarch64-apple-darwin",
        "verified_step": "memory_lab_native_tests",
        "rustc": "1.89.0",
        "tests_passed": passed,
        "tests_ignored": ignored,
        "run_duration_us": duration,
        "primary_sha256": anchors.files,
        "release_observed": true,
        "local_logical_jobs_passed": 0,
        "hosted_credit": 0,
        "full_campaign_permission": false,
    }))
}

fn cli(
    mut args: impl Iterator<Item = OsString>,
    review: fn(&Anchors, &Directory) -> io::Result<Value>,
) -> io::Result<()> {
    let [Some(artifacts), Some(input), None] = [args.next(), args.next(), args.next()] else {
        return Err(io::Error::other(
            "expected local Mac primary records and external anchors",
        ));
    };
    let anchors: Anchors = serde_json::from_slice(&read_member(Path::new(&input), 16 * 1024)?)?;
    let dir = Directory::open(Path::new(&artifacts)).map_err(io::Error::other)?;
    let report = review(&anchors, &dir)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

pub(crate) fn format_cli(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    cli(args, review_format)
}

pub(crate) fn topology_cli(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    cli(args, review_topology)
}

pub(crate) fn native_cli(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    cli(args, review_native)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_exact_monotonic_microseconds_and_native_host() -> io::Result<()> {
        assert_eq!(micros("1933933.628209"), Some(1_933_933_628_209));
        assert_eq!(micros("1.1"), None);
        assert_eq!(micros("+1.000000"), None);
        assert_eq!(micros("18446744073709551615.000000"), None);
        let valid = b"rustc 1.89.0 (example 2025-08-04)\nbinary: rustc\nhost: aarch64-apple-darwin\nrelease: 1.89.0\n";
        assert!(native_rustc(valid, "1.89.0")?);
        assert!(!native_rustc(valid, "1.100.1")?);
        assert!(!native_rustc(
            &[valid.as_slice(), b"host: x86_64-apple-darwin\n"].concat(),
            "1.89.0",
        )?);
        Ok(())
    }

    #[test]
    fn native_memory_lab_scope_must_match_the_test_roster() -> io::Result<()> {
        let verified = "Running unittests src/lib.rs (debug/deps/kvalah_memory_lab-abcd)\n\
                        running 60 tests\n\
                        test result: ok. 55 passed; 0 failed; 5 ignored; 0 measured; 0 filtered out; finished in 0.25s\n";
        assert_eq!(native_test_counts(verified.as_bytes())?, (55, 5));
        for incomplete in [
            verified.replace("kvalah_memory_lab", "kvalah_worker"),
            verified.replace("60 tests", "61 tests"),
            verified.replace("0 filtered out", "1 filtered out"),
            verified.replace("0 failed", "1 failed"),
            verified.repeat(2),
        ] {
            assert!(native_test_counts(incomplete.as_bytes()).is_err());
        }
        Ok(())
    }
}
